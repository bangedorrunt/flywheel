//! Real SEP-3415 toron events client (bd-si4b5 Phase B, ADR-0039 D7/D8).
//!
//! The pure kernel (`events_bridge`) owns every decision; this module only
//! moves bytes: `events/subscribe`, `events/stream` (SSE, resumed from the
//! persisted cursor / `Last-Event-ID`), and `events/poll` as the fallback when a
//! stream cannot be established. Every wire parse here is a pure function with
//! a recorded-SEP-fixture test, so no live daemon is needed to prove it.

use crate::events_bridge::{BridgeEvent, Page, decode_stream_frame};

/// The one HTTP seam. The real impl uses `ureq`; tests use a recorded fixture.
pub trait EventsRpc: Send {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
        last_event_id: Option<&str>,
    ) -> Result<serde_json::Value, String>;
    fn stream(
        &self,
        params: serde_json::Value,
        last_event_id: Option<&str>,
        on_data: &mut dyn FnMut(&str),
    ) -> Result<(), String>;
}

/// Live JSON-RPC over toron's `/mcp` mount. The bearer token is read from a
/// 0600 file on EVERY request (bd-5vi2x) and re-read on 401, so a rotation
/// takes effect without a restart and never lives in the process env.
pub struct UreqRpc {
    endpoint: String,
    token_path: String,
    agent: ureq::Agent,
}

/// bd-5vi2x: a revoked/rotated token yields a 401; re-read the 0600 file and
/// retry ONCE with the fresh value. Generic so the revoke path is testable with
/// a fake sender (no live daemon). Never logs the token.
pub fn post_with_token_reread<T, E>(
    token_path: &std::path::Path,
    mut send: impl FnMut(&str) -> Result<T, E>,
    is_unauthorized: impl Fn(&E) -> bool,
) -> Result<T, String>
where
    E: std::fmt::Display,
{
    let token = crate::events_tokens::read_token_file(token_path)?;
    match send(&token) {
        Ok(v) => Ok(v),
        Err(e) if is_unauthorized(&e) => {
            let fresh = crate::events_tokens::read_token_file(token_path)?;
            if fresh == token {
                return Err("toron events unauthorized (token unchanged)".to_string());
            }
            send(&fresh).map_err(|e| format!("toron events request failed after re-read: {e}"))
        }
        Err(e) => Err(format!("toron events request failed: {e}")),
    }
}

/// bd-keokq: mirror core's `encodeHeaderValue` — a params.name that is not a
/// clean printable token travels as the `=?base64?<utf8>?=` sentinel, which
/// toron's Mcp-Name middleware decodes before comparing.
fn encode_mcp_name(name: &str) -> String {
    let plain = !name.is_empty()
        && name.trim() == name
        && name
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        && !(name.starts_with("=?base64?") && name.ends_with("?="));
    if plain {
        return name.to_string();
    }
    use base64::Engine as _;
    format!(
        "=?base64?{}?=",
        base64::engine::general_purpose::STANDARD.encode(name)
    )
}

/// Mcp-Name for an `events/*` request body: the params.name when the method
/// carries one, encoded like core's wire. `None` leaves the header unset.
fn mcp_name_for_body(method: &str, body: &str) -> Option<String> {
    if !method.starts_with("events/") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let name = value.get("params")?.get("name")?.as_str()?;
    Some(encode_mcp_name(name))
}

impl UreqRpc {
    pub fn new(url: &str, token_path: &str) -> Self {
        let endpoint = if url.ends_with("/mcp") {
            url.to_string()
        } else {
            format!("{}/mcp", url.trim_end_matches('/'))
        };
        Self {
            endpoint,
            token_path: token_path.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(8))
                .build(),
        }
    }

    fn post_once(
        &self,
        token: &str,
        method: &str,
        body: &str,
        last_event_id: Option<&str>,
    ) -> Result<ureq::Response, Box<ureq::Error>> {
        let mut req = self
            .agent
            .post(&self.endpoint)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("MCP-Protocol-Version", "2026-07-28")
            .set("mcp-method", method)
            .set("Authorization", &format!("Bearer {token}"));
        // bd-keokq: named events/* requests carry Mcp-Name mirroring
        // params.name, or toron's middleware refuses them with -32020.
        if let Some(name) = mcp_name_for_body(method, body) {
            req = req.set("Mcp-Name", &name);
        }
        if let Some(id) = last_event_id {
            req = req.set("Last-Event-ID", id);
        }
        req.send_string(body).map_err(Box::new)
    }

    fn post(
        &self,
        method: &str,
        body: &str,
        last_event_id: Option<&str>,
    ) -> Result<ureq::Response, String> {
        let path = std::path::Path::new(&self.token_path);
        post_with_token_reread(
            path,
            |token| self.post_once(token, method, body, last_event_id),
            |e| matches!(**e, ureq::Error::Status(401, _)),
        )
    }
}

impl EventsRpc for UreqRpc {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
        last_event_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let id = 1u64;
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method,
            "params": with_client_caps(params),
        })
        .to_string();
        let resp = self.post(method, &body, last_event_id)?;
        let parsed: serde_json::Value = resp
            .into_string()
            .map_err(|e| format!("toron events response unreadable: {e}"))?
            .parse()
            .map_err(|e| format!("toron events response not json: {e}"))?;
        if let Some(err) = parsed.get("error") {
            return Err(format!("toron events {method} refused: {err}"));
        }
        Ok(parsed.get("result").cloned().unwrap_or(parsed))
    }

    fn stream(
        &self,
        params: serde_json::Value,
        last_event_id: Option<&str>,
        on_data: &mut dyn FnMut(&str),
    ) -> Result<(), String> {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "events/stream",
            "params": with_client_caps(params),
        })
        .to_string();
        let resp = self.post("events/stream", &body, last_event_id)?;
        use std::io::BufRead as _;
        let reader = std::io::BufReader::new(resp.into_reader());
        for line in reader.lines() {
            let line = line.map_err(|e| format!("toron events stream read failed: {e}"))?;
            if let Some(data) = line.strip_prefix("data:") {
                on_data(data.trim());
            }
        }
        Ok(())
    }
}

/// Pure parse of an `events/subscribe` result -> (subscription id, expiry us,
/// cursor). A malformed result is a typed failure, never a panic.
pub fn subscription_from_result(v: &serde_json::Value) -> Result<(String, i64, String), String> {
    let id = v
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "events/subscribe returned no id".to_string())?;
    let expires = v
        .get("expiresAt")
        .and_then(serde_json::Value::as_i64)
        .or_else(|| {
            v.get("refreshBefore")
                .and_then(serde_json::Value::as_str)
                .and_then(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()
                        .map(|dt| dt.timestamp_micros())
                })
        })
        .unwrap_or(0);
    let cursor = v
        .get("cursor")
        .map(|c| match c {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    Ok((id.to_string(), expires, cursor))
}

/// SEP-3415 Final G10: every events/* request declares the extension in
/// `params._meta["io.modelcontextprotocol/clientCapabilities"]`.
pub fn with_client_caps(params: serde_json::Value) -> serde_json::Value {
    let mut p = params;
    let meta = p
        .as_object_mut()
        .unwrap()
        .entry("_meta")
        .or_insert_with(|| serde_json::json!({}));
    let meta_obj = meta.as_object_mut().unwrap();
    meta_obj
        .entry("io.modelcontextprotocol/protocolVersion")
        .or_insert_with(|| serde_json::Value::String("2026-07-28".to_string()));
    let caps = meta
        .as_object_mut()
        .unwrap()
        .entry("io.modelcontextprotocol/clientCapabilities")
        .or_insert_with(|| serde_json::json!({}));
    caps.as_object_mut()
        .unwrap()
        .entry("extensions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .unwrap()
        .insert(
            "io.modelcontextprotocol/events".into(),
            serde_json::json!({}),
        );
    p
}

/// Pure parse of an `events/poll` result into the kernel's `Page`.
pub fn page_from_poll(v: &serde_json::Value) -> Page {
    let events: Vec<BridgeEvent> = v
        .get("events")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = row
                        .get("eventId")
                        .or_else(|| row.get("event_id"))
                        .or_else(|| row.get("id"))
                        .and_then(serde_json::Value::as_str)?;
                    let kind = row
                        .get("name")
                        .or_else(|| row.get("kind"))
                        .and_then(serde_json::Value::as_str)?;
                    Some(BridgeEvent {
                        id: id.to_string(),
                        kind: kind.to_string(),
                        // Keep only ids: the body is never carried past this
                        // seam, so a log or a hint cannot leak it (ADR-0039 D8).
                        payload: serde_json::json!({"event_id": id, "name": kind}).to_string(),
                        importance: row
                            .get("data")
                            .and_then(|d| d.get("importance"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let next_cursor = v
        .get("cursor")
        .map(|c| match c {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    Page {
        events,
        next_cursor,
        gap: v
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        truncated: false,
    }
}

/// One client bound to a pin-scoped subscription. `subscribe` runs once; the
/// stored id is reused on every poll, and the caller persists the cursor via
/// the kernel's `JournalCursor` command.
pub struct ToronEventsClient<R: EventsRpc> {
    rpc: R,
    name: String,
    ttl_us: i64,
    sub_id: String,
}

impl<R: EventsRpc> ToronEventsClient<R> {
    pub fn new(rpc: R, name: &str, ttl_secs: u64) -> Self {
        Self {
            rpc,
            name: name.to_string(),
            ttl_us: (ttl_secs * 1_000_000) as i64,
            sub_id: String::new(),
        }
    }

    /// `events/subscribe` with TTL <= 24h. Idempotent per client: a second call
    /// re-subscribes only after expiry (the caller checks `expires_us`).
    pub fn subscribe(&mut self) -> Result<i64, String> {
        let result = self.rpc.call(
            "events/subscribe",
            serde_json::json!({
                "name": self.name,
                "arguments": {"ttl_us": self.ttl_us},
                "delivery": {"mode": "stream"},
            }),
            None,
        )?;
        let (id, expires, _cursor) = subscription_from_result(&result)?;
        self.sub_id = id;
        Ok(expires)
    }

    /// Try the SSE stream first; on any transport failure fall back to
    /// `events/poll` (the Phase A door). The callback frames are decoded and
    /// folded into one page so the kernel sees the same shape either way.
    pub fn fetch(&self, cursor: &str) -> Result<Page, String> {
        if self.sub_id.is_empty() {
            return Err("events client is not subscribed".to_string());
        }
        match self.try_stream(cursor) {
            Ok(Some(page)) => Ok(page),
            Ok(None) | Err(_) => {
                let result = self.rpc.call(
                    "events/poll",
                    serde_json::json!({
                        "subscriptionId": self.sub_id,
                        "cursor": cursor,
                    }),
                    Some(cursor),
                )?;
                Ok(page_from_poll(&result))
            }
        }
    }

    fn try_stream(&self, cursor: &str) -> Result<Option<Page>, String> {
        let sub = self.sub_id.clone();
        let mut events: Vec<BridgeEvent> = Vec::new();
        let mut next_cursor = cursor.to_string();
        let mut gap = false;
        let mut terminated = false;
        self.rpc.stream(
            serde_json::json!({
                "subscriptionId": sub.clone(),
                "cursor": cursor,
            }),
            Some(cursor),
            &mut |data| {
                let Some(frame) = decode_stream_frame(data, &sub) else {
                    return;
                };
                let cursor_opt = frame.cursor.clone();
                if frame.terminated {
                    terminated = true;
                }
                match frame.method.as_str() {
                    "notifications/events/event" if !frame.event_id.is_empty() => {
                        events.push(BridgeEvent {
                            id: frame.event_id,
                            kind: frame.event_name,
                            payload: String::new(),
                            importance: frame.importance,
                        });
                    }
                    "notifications/events/active" if frame.truncated => gap = true,
                    _ => {}
                }
                if (gap || terminated)
                    && let Some(c) = cursor_opt
                {
                    next_cursor = c;
                }
            },
        )?;
        if events.is_empty() && !gap && !terminated {
            return Ok(None);
        }
        Ok(Some(Page {
            events,
            next_cursor,
            gap,
            truncated: false,
        }))
    }
}

impl<R: EventsRpc> crate::events_bridge::EventsTransport for ToronEventsClient<R> {
    fn poll(&self, subscription: &str, cursor: &str) -> Result<Page, String> {
        // The stored subscription id wins; the arg is the fallback for a
        // caller that supplies the id directly (and for the no-op seam).
        let sub = if self.sub_id.is_empty() {
            subscription
        } else {
            &self.sub_id
        };
        let _ = sub; // routing is carried by the sub id inside the RPC params
        self.fetch(cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorded SEP-3415 exchange (no live daemon, no network).
    struct RecordedRpc {
        subscribe: Result<serde_json::Value, String>,
        stream: Result<Vec<String>, String>,
        poll: Result<serde_json::Value, String>,
    }
    impl EventsRpc for RecordedRpc {
        fn call(
            &self,
            method: &str,
            _params: serde_json::Value,
            _last_event_id: Option<&str>,
        ) -> Result<serde_json::Value, String> {
            match method {
                "events/subscribe" => self.subscribe.clone(),
                "events/poll" => self.poll.clone(),
                other => Err(format!("unexpected call {other}")),
            }
        }
        fn stream(
            &self,
            _params: serde_json::Value,
            _last_event_id: Option<&str>,
            on_data: &mut dyn FnMut(&str),
        ) -> Result<(), String> {
            match &self.stream {
                Ok(frames) => {
                    for f in frames {
                        on_data(f);
                    }
                    Ok(())
                }
                Err(e) => Err(e.clone()),
            }
        }
    }

    fn rpc(
        stream: Result<Vec<String>, String>,
        poll: Result<serde_json::Value, String>,
    ) -> RecordedRpc {
        RecordedRpc {
            subscribe: Ok(
                serde_json::json!({"id": "sub-1", "expiresAt": 9_000_000_000i64, "cursor": "0"}),
            ),
            stream,
            poll,
        }
    }

    /// A fake that speaks toron's real `events/*` JSON-RPC surface: subscribe
    /// returns the server's `{id, refreshBefore, cursor}` shape, and both
    /// stream and poll refuse a request without the returned subscription id.
    struct RealSurfaceRpc {
        subscribed: std::cell::Cell<bool>,
        stream_fails: bool,
    }

    impl EventsRpc for RealSurfaceRpc {
        fn call(
            &self,
            method: &str,
            params: serde_json::Value,
            _last_event_id: Option<&str>,
        ) -> Result<serde_json::Value, String> {
            match method {
                "events/subscribe" => {
                    assert_eq!(params["name"], "mail.addressed", "catalogue name: {params}");
                    assert!(
                        params["arguments"]["ttl_us"].is_number(),
                        "ttl belongs in arguments: {params}"
                    );
                    assert_eq!(
                        params["delivery"]["mode"], "stream",
                        "delivery is an object with a mode: {params}"
                    );
                    self.subscribed.set(true);
                    Ok(serde_json::json!({
                        "resultType": "complete",
                        "id": "sub-real",
                        "refreshBefore": "2026-11-23T00:00:00.000000Z",
                        "cursor": "0",
                    }))
                }
                "events/poll" => {
                    assert!(self.subscribed.get(), "subscribe must come first");
                    assert_eq!(
                        params["subscriptionId"], "sub-real",
                        "poll must name the subscription: {params}"
                    );
                    Ok(serde_json::json!({
                        "resultType": "complete",
                        "events": [{
                            "eventId": "evt-real-1",
                            "name": "mail.addressed",
                            "timestamp": 1_700_000_000,
                            "data": {
                                "project": "flywheel",
                                "senderPin": "SlateHarbor",
                                "correlationId": "c-1",
                                "importance": "urgent",
                            },
                        }],
                        "cursor": "7",
                        "hasMore": false,
                    }))
                }
                other => panic!("unexpected method {other}"),
            }
        }

        fn stream(
            &self,
            params: serde_json::Value,
            _last_event_id: Option<&str>,
            on_data: &mut dyn FnMut(&str),
        ) -> Result<(), String> {
            assert!(self.subscribed.get(), "subscribe must come first");
            assert_eq!(
                params["subscriptionId"], "sub-real",
                "stream must name the subscription: {params}"
            );
            if self.stream_fails {
                return Err("stream unavailable".into());
            }
            on_data(
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/events/event",
                    "params": {
                        "_meta": {"io.modelcontextprotocol/subscriptionId": "sub-real"},
                        "event": {
                            "eventId": "evt-real-1",
                            "name": "mail.addressed",
                            "data": {"project": "flywheel", "senderPin": "SlateHarbor", "importance": "urgent"},
                        },
                    },
                })
                .to_string(),
            );
            Ok(())
        }
    }

    fn real_surface_subscription(stream_fails: bool) -> ToronEventsClient<RealSurfaceRpc> {
        let mut client = ToronEventsClient::new(
            RealSurfaceRpc {
                subscribed: std::cell::Cell::new(false),
                stream_fails,
            },
            "mail.addressed",
            3600,
        );
        let expires = client
            .subscribe()
            .expect("subscribe against the real shape");
        assert!(expires > 0, "refreshBefore must be parsed: {expires}");
        client
    }

    #[test]
    fn real_surface_stream_feeds_one_typed_urgent_notice_to_the_plugin() {
        let client = real_surface_subscription(false);
        let page = client.fetch("0").expect("stream fetch");
        assert_eq!(page.events.len(), 1);
        let notice =
            crate::events_bridge::event_to_notice(&page.events[0], "", "").expect("notice");
        let frame = crate::events_bridge::notice_to_rpc(&notice);
        assert_eq!(frame["params"]["meta"]["importance"], "urgent");
        assert!(
            frame["params"]["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("[wake] "))
        );
        assert_eq!(frame["params"]["meta"]["event_id"], "evt-real-1");
    }

    #[test]
    fn real_surface_poll_fallback_feeds_one_typed_urgent_notice() {
        let client = real_surface_subscription(true);
        let page = client.fetch("0").expect("poll fallback");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].importance.as_deref(), Some("urgent"));
        assert_eq!(page.next_cursor, "7");
    }

    #[test]
    fn subscribe_parses_the_pin_scoped_subscription() {
        let mut client = ToronEventsClient::new(
            rpc(Ok(vec![]), Ok(serde_json::Value::Null)),
            "mail.addressed",
            3600,
        );
        let expires = client.subscribe().expect("subscribe");
        assert_eq!(expires, 9_000_000_000);
        assert_eq!(client.sub_id, "sub-1");
    }

    #[test]
    fn stream_events_become_one_page_and_never_carry_the_body() {
        let frames = vec![
            serde_json::json!({
                "method":"notifications/events/event",
                "params":{"_meta":{"io.modelcontextprotocol/subscriptionId":"sub-1"},
                          "event":{"eventId":"e1","name":"mail.addressed","body":"SECRET BODY"}}
            })
            .to_string(),
        ];
        let mut client = ToronEventsClient::new(
            rpc(Ok(frames), Ok(serde_json::Value::Null)),
            "mail.addressed",
            3600,
        );
        client.subscribe().expect("subscribe");
        let page = client.fetch("0").expect("fetch");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].id, "e1");
        assert!(!page.events[0].payload.contains("SECRET BODY"));
    }

    #[test]
    fn a_stream_failure_falls_back_to_poll() {
        let poll = serde_json::json!({
            "events":[{"eventId":"p1","name":"role.changed","body":"SECRET"}],
            "cursor":"7", "truncated": false
        });
        let mut client = ToronEventsClient::new(
            rpc(Err("stream down".to_string()), Ok(poll)),
            "mail.addressed",
            3600,
        );
        client.subscribe().expect("subscribe");
        let page = client.fetch("0").expect("fallback poll");
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].id, "p1");
        assert_eq!(page.next_cursor, "7");
        assert!(!page.events[0].payload.contains("SECRET"));
    }

    #[test]
    fn a_gap_stream_frame_is_a_resync_page() {
        let frames =
            vec![serde_json::json!({
            "method":"notifications/events/active",
            "params":{"_meta":{"io.modelcontextprotocol/subscriptionId":"sub-1"},"cursor":"42","truncated":true,"heartbeatMs":15000}
        }).to_string()];
        let mut client = ToronEventsClient::new(
            rpc(Ok(frames), Ok(serde_json::Value::Null)),
            "mail.addressed",
            3600,
        );
        client.subscribe().expect("subscribe");
        let page = client.fetch("0").expect("fetch");
        assert!(page.gap);
        assert_eq!(page.next_cursor, "42");
    }

    #[test]
    fn a_revoked_token_401_reloads_the_file_and_retries_with_the_fresh_one() {
        let dir = std::env::temp_dir().join(format!("fw-revoke-reread-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("seat.token");
        crate::events_tokens::write_token_file(&path, "revoked").expect("write revoked");
        let mut seen = Vec::new();
        let result: Result<&str, String> = post_with_token_reread(
            &path,
            |token| {
                seen.push(token.to_string());
                if token == "revoked" {
                    crate::events_tokens::write_token_file(&path, "fresh").expect("fresh token");
                    Err("401")
                } else {
                    Ok("ok")
                }
            },
            |e| *e == "401",
        );
        assert_eq!(result.unwrap(), "ok");
        assert_eq!(seen, vec!["revoked", "fresh"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-rrlo2: toron's events surface refuses requests without the protocol
    /// version and the extension declaration in `_meta`.
    #[test]
    fn events_requests_declare_the_protocol_version() {
        let params = super::with_client_caps(serde_json::json!({}));
        let meta = params.get("_meta").expect("_meta on every events request");
        assert_eq!(
            meta.get("io.modelcontextprotocol/protocolVersion")
                .and_then(serde_json::Value::as_str),
            Some("2026-07-28"),
            "events need the 2026-07-28 protocol version: {meta}"
        );
        assert!(
            meta.get("io.modelcontextprotocol/clientCapabilities")
                .and_then(|c| c.get("extensions"))
                .and_then(|e| e.get("io.modelcontextprotocol/events"))
                .is_some(),
            "events need the extension declaration: {meta}"
        );
    }

    /// bd-rrlo2: the events router also reads the method from a header.
    #[test]
    fn events_requests_carry_the_mcp_method_header() {
        let src = include_str!("events_client.rs");
        assert!(
            src.contains(".set(\"mcp-method\", method)"),
            "post_once must send the mcp-method header"
        );
    }

    /// A fake that enforces what toron's Streamable HTTP layer enforces
    /// before it dispatches an `events/*` method: -32020 for a missing or
    /// mismatched `mcp-method` / `MCP-Protocol-Version` header, -32602 for a
    /// missing `_meta` protocolVersion. The wire is read from raw HTTP, so a
    /// client that omits a header cannot pass by lying to the RPC port.
    fn strict_events_server(log: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> String {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                    if let Some(head_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
                        let need = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + need {
                            break;
                        }
                    }
                }
                let raw = String::from_utf8_lossy(&buf);
                let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                let header = |name: &str| {
                    head.lines().find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            (k.trim().eq_ignore_ascii_case(name)).then(|| v.trim().to_string())
                        })
                    })
                };
                let req: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let method = req["method"].as_str().unwrap_or("").to_string();
                let meta_version =
                    req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
                        .as_str()
                        .map(str::to_string);
                let param_name = req["params"]["name"].as_str().map(str::to_string);
                log.lock().expect("log").push(format!(
                    "{method}:mcp-method={:?}:mcp-name={:?}:version={meta_version:?}",
                    header("mcp-method"),
                    header("mcp-name"),
                ));
                let method_header = header("mcp-method");
                let version_header = header("mcp-protocol-version");
                // bd-keokq: mirror toron's Mcp-Name middleware — a named
                // events/* request without a matching Mcp-Name is refused.
                fn name_matches(header: Option<&str>, expected: &str) -> bool {
                    let Some(h) = header else { return false };
                    if h == expected {
                        return true;
                    }
                    let inner = h
                        .strip_prefix("=?base64?")
                        .and_then(|v| v.strip_suffix("?="));
                    let Some(b64) = inner else { return false };
                    use base64::Engine as _;
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                        return false;
                    };
                    String::from_utf8(bytes).as_deref() == Ok(expected)
                }
                let named = matches!(
                    method.as_str(),
                    "events/poll" | "events/stream" | "events/subscribe" | "events/unsubscribe"
                ) && param_name.is_some();
                let error = if method_header.as_deref() != Some(method.as_str()) {
                    Some((-32020, "missing or mismatched Mcp-Method header"))
                } else if named
                    && !name_matches(
                        header("mcp-name").as_deref(),
                        param_name.as_deref().unwrap_or_default(),
                    )
                {
                    Some((-32020, "Mcp-Name header must match params.name"))
                } else if version_header.is_none() {
                    Some((-32020, "Missing MCP-Protocol-Version header"))
                } else if meta_version.is_none() {
                    Some((-32602, "Missing protocolVersion in _meta"))
                } else if version_header.as_deref() != meta_version.as_deref() {
                    Some((-32020, "MCP-Protocol-Version header does not match _meta"))
                } else {
                    None
                };
                let payload = if let Some((code, msg)) = error {
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": 1,
                        "error": {"code": code, "message": msg},
                    })
                } else {
                    match method.as_str() {
                        "events/subscribe" => serde_json::json!({
                            "jsonrpc": "2.0", "id": 1,
                            "result": {"id": "s1", "expiresAt": 9_000_000_000i64, "cursor": "0"},
                        }),
                        "events/poll" => serde_json::json!({
                            "jsonrpc": "2.0", "id": 1,
                            "result": {
                                "events": [{
                                    "eventId": "evt-strict-1", "name": "mail.addressed",
                                    "data": {"project": "flywheel", "importance": "normal"},
                                }],
                                "cursor": "7", "truncated": false,
                            },
                        }),
                        _ => serde_json::json!({
                            "jsonrpc": "2.0", "id": 1,
                            "error": {"code": -32601, "message": "not available in this host"},
                        }),
                    }
                };
                let out = payload.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                    out.len()
                );
                let _ = s.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn real_events_server_accepts_the_client_wire_and_serves_a_page() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let url = strict_events_server(log.clone());
        let dir = std::env::temp_dir().join(format!("fw-strict-events-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let token_path = dir.join("token");
        std::fs::write(&token_path, "test-token").expect("token file");
        let rpc = UreqRpc::new(&url, token_path.to_str().expect("path"));
        let mut client = ToronEventsClient::new(rpc, "mail.addressed", 3600);
        client
            .subscribe()
            .expect("the strict server accepts subscribe");
        let page = client.fetch("0").expect("the strict server accepts poll");
        assert_eq!(page.events.len(), 1, "one real occurrence becomes one page");
        let seen = log.lock().expect("log").join("\n");
        assert!(
            seen.contains("events/subscribe:mcp-method=Some(\"events/subscribe\")"),
            "the real server saw the method header: {seen}"
        );
        assert!(
            seen.contains("version=Some(\"2026-07-28\")"),
            "the real server saw the meta version: {seen}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-keokq: UreqRpc sends Mcp-Name mirroring params.name on named
    /// events/* requests. The strict server enforces it like toron's
    /// middleware, so this is RED until the client sends the header.
    #[test]
    fn subscribe_sends_mcp_name_matching_params_name() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let url = strict_events_server(log.clone());
        let dir = std::env::temp_dir().join(format!("fw-mcp-name-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let token_path = dir.join("token");
        std::fs::write(&token_path, "test-token").expect("token file");
        let rpc = UreqRpc::new(&url, token_path.to_str().expect("path"));
        let mut client = ToronEventsClient::new(rpc, "mail.addressed", 3600);
        client
            .subscribe()
            .expect("the strict server accepts subscribe with Mcp-Name");
        let seen = log.lock().expect("log").join("\n");
        assert!(
            seen.contains("mcp-name=Some(\"mail.addressed\")"),
            "the real server saw Mcp-Name mirroring params.name: {seen}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// bd-keokq: the Mcp-Name encoding mirrors core's `encodeHeaderValue` —
    /// clean printable names go plain, anything else travels as the
    /// `=?base64?<utf8>?=` sentinel toron's middleware decodes.
    #[test]
    fn mcp_name_encoding_mirrors_core_wire() {
        assert_eq!(super::encode_mcp_name("mail.addressed"), "mail.addressed");
        assert_eq!(
            super::encode_mcp_name("a b"),
            "a b",
            "spaces are valid field bytes, sent plain like core"
        );
        assert_eq!(
            super::encode_mcp_name("caf\u{e9}"),
            "=?base64?Y2Fmw6k=?=",
            "non-ASCII travels as the sentinel",
        );
        assert_eq!(
            super::mcp_name_for_body("events/subscribe", r#"{"params":{"name":"x.y"}}"#),
            Some("x.y".to_string())
        );
        assert_eq!(
            super::mcp_name_for_body("events/poll", r#"{"params":{"cursor":"7"}}"#),
            None,
            "unnamed requests leave the header unset"
        );
        assert_eq!(
            super::mcp_name_for_body("tools/call", r#"{"params":{"name":"x.y"}}"#),
            None,
            "non-events methods are untouched"
        );
    }
}
