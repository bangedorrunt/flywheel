//! The one HTTP door from flywheel to `toron serve`'s `/v1/*` routes.
//!
//! toron serve is the only writer of toron's store (architecture proposal
//! step 2), so a write flywheel needs goes here. A daemon that does not
//! answer is a loud error: flywheel never writes toron's store itself.

use anyhow::{Result, anyhow};
use serde_json::Value;

/// toron serve's address with any `/mcp` suffix cut.
pub fn base_url() -> String {
    let raw = crate::mail::toron_address();
    let trimmed = raw.trim().trim_end_matches('/');
    trimmed.strip_suffix("/mcp").unwrap_or(trimmed).to_string()
}

/// One `/v1/admin` verb; a non-200 answer is an error carrying its message.
pub fn admin(verb: &Value) -> Result<Value> {
    let (status, v) = post_v1("/v1/admin", verb)?;
    if status == 200 {
        return Ok(v);
    }
    Err(anyhow!(
        "toron serve refused {}: {}",
        verb["verb"],
        v["error"].as_str().unwrap_or("no reason given")
    ))
}

/// Send one plain message as `sender` through toron serve.
pub fn send(project: &str, sender: &str, to: &[&str], subject: &str, body: &str) -> Result<Value> {
    admin(&serde_json::json!({
        "verb": "send",
        "project": project,
        "sender": sender,
        "to": to,
        "subject": subject,
        "body": body,
    }))
}

/// The head of `pin`'s inbox log in `project`, or 0 when toron serve cannot
/// say (the wake line then names no watermark).
pub fn inbox_head(project: &str, pin: &str) -> u64 {
    admin(&serde_json::json!({"verb": "head", "project": project, "who": pin}))
        .ok()
        .and_then(|v| v["head"].as_u64())
        .unwrap_or(0)
}

/// POST `body` to `path` and return the status with the JSON reply. A 4xx or
/// 5xx with a JSON body is an answer, not an error; only an unreachable or
/// non-JSON daemon is.
pub fn post_v1(path: &str, body: &Value) -> Result<(u16, Value)> {
    let url = format!("{}{path}", base_url());
    let resp = match ureq::post(&url)
        .timeout(std::time::Duration::from_secs(30))
        .send_json(body)
    {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(anyhow!("toron serve at {url} did not answer: {e}")),
    };
    let status = resp.status();
    let v: Value = resp
        .into_json()
        .map_err(|e| anyhow!("toron serve at {url} sent no JSON ({status}): {e}"))?;
    Ok((status, v))
}
