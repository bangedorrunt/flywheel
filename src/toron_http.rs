//! The one HTTP door from flywheel to `toron serve`'s `/v1/*` routes.
//!
//! toron serve is the only writer of toron's store (architecture proposal
//! step 2), so a write flywheel needs goes here. A daemon that does not
//! answer is a loud error: flywheel never writes toron's store itself.

use anyhow::{Result, anyhow};
use serde_json::Value;

/// The seat credential this process carries, if any: the token in the file
/// `TORON_TOKEN_FILE` names (architecture step 3). Seat launch sets it in the
/// pane; toron serve then lets the caller act only as that seat. The
/// operator's own shell has none. A named file that cannot be read is an
/// error, so a seat never falls back to acting as the operator.
pub fn seat_token() -> Result<Option<String>> {
    let Some(path) = std::env::var_os(TOKEN_FILE_ENV).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(path);
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| anyhow!("{TOKEN_FILE_ENV} {} cannot be read: {e}", path.display()))?;
    let token = raw.trim();
    if token.is_empty() {
        return Err(anyhow!("{TOKEN_FILE_ENV} {} is empty", path.display()));
    }
    Ok(Some(token.to_string()))
}

/// The env var naming a seat's token file, shared with the toron CLI and the
/// events adapters.
pub const TOKEN_FILE_ENV: &str = "TORON_TOKEN_FILE";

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
    post_v1_at(&base_url(), path, body)
}

/// [`post_v1`] to the serve at `base`.
pub fn post_v1_at(base: &str, path: &str, body: &Value) -> Result<(u16, Value)> {
    let url = format!("{base}{path}");
    let mut req = ureq::post(&url).timeout(std::time::Duration::from_secs(30));
    if let Some(token) = seat_token()? {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    let resp = match req.send_json(body) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A seat carries its credential by file; the operator's shell carries
    /// none; a named file that is missing or empty is an error, never a
    /// silent fall back to acting as the operator.
    #[test]
    fn seat_token_reads_the_named_file_or_refuses() {
        let _g = crate::config::lock_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("seat.token");
        unsafe { std::env::remove_var(TOKEN_FILE_ENV) };
        assert_eq!(seat_token().expect("no file named"), None);

        unsafe { std::env::set_var(TOKEN_FILE_ENV, &file) };
        assert!(format!("{}", seat_token().unwrap_err()).contains("cannot be read"));
        std::fs::write(&file, "  \n").expect("write");
        assert!(format!("{}", seat_token().unwrap_err()).contains("is empty"));
        std::fs::write(&file, "tok-123\n").expect("write");
        assert_eq!(seat_token().expect("read").as_deref(), Some("tok-123"));
        unsafe { std::env::remove_var(TOKEN_FILE_ENV) };
    }
}
