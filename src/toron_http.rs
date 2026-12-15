//! The one HTTP door from flywheel to `toron serve`'s `/v1/*` routes.
//!
//! toron serve is the only writer of toron's store (architecture proposal
//! step 2), so a write flywheel needs goes here. No configured address, or a
//! daemon that does not answer, is a loud error: flywheel never falls back
//! to writing toron's store itself.

use anyhow::{Result, anyhow};
use serde_json::Value;

/// `TORON_MCP_URL` / `stack.toml` `toron_url` with any `/mcp` suffix cut.
pub fn base_url() -> Result<String> {
    let raw = crate::config::toron_url().ok_or_else(|| {
        anyhow!("toron serve has no address: set toron_url in stack.toml (`toron stack init`)")
    })?;
    let trimmed = raw.trim().trim_end_matches('/');
    Ok(trimmed.strip_suffix("/mcp").unwrap_or(trimmed).to_string())
}

/// POST `body` to `path` and return the status with the JSON reply. A 4xx or
/// 5xx with a JSON body is an answer, not an error; only an unreachable or
/// non-JSON daemon is.
pub fn post_v1(path: &str, body: &Value) -> Result<(u16, Value)> {
    let url = format!("{}{path}", base_url()?);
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
