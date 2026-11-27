//! bd-events-plugin-pins-5h110: the plugin stamps its pinned build id into the
//! seat stateDir at load. A shared opencode server keeps its first module
//! cached across reinstalls, so a missing or stale marker is a hard failure.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs;
use std::path::Path;

pub fn verify_opencode_load_marker(seat_dir: &Path, expected_rev: &str) -> Result<()> {
    let marker_path = seat_dir.join("state/load-marker.json");
    let raw = fs::read_to_string(&marker_path).with_context(|| {
        format!(
            "missing plugin load marker {} (restart opencode serve)",
            marker_path.display()
        )
    })?;
    let marker: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid plugin load marker {}", marker_path.display()))?;
    let rev = marker
        .get("rev")
        .and_then(Value::as_str)
        .unwrap_or("missing");
    if rev != expected_rev {
        bail!(
            "running opencode server loaded {}, pinned {}: restart opencode serve",
            rev,
            expected_rev
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn opencode_load_marker_fails_on_mismatch_and_passes_on_pin() {
        let dir = TempDir::new().unwrap();
        let seat = dir.path().join("seat");
        fs::create_dir_all(seat.join("state")).unwrap();
        assert!(verify_opencode_load_marker(&seat, "pinned-rev").is_err());
        fs::write(
            seat.join("state/load-marker.json"),
            json!({"package": "opencode-mcp-events", "version": "0.1.0", "rev": "old-rev"})
                .to_string(),
        )
        .unwrap();
        let err = verify_opencode_load_marker(&seat, "pinned-rev")
            .unwrap_err()
            .to_string();
        assert!(err.contains("restart opencode serve"), "{err}");
        assert!(err.contains("loaded old-rev, pinned pinned-rev"), "{err}");
        fs::write(
            seat.join("state/load-marker.json"),
            json!({"package": "opencode-mcp-events", "version": "0.1.0", "rev": "pinned-rev"})
                .to_string(),
        )
        .unwrap();
        assert!(verify_opencode_load_marker(&seat, "pinned-rev").is_ok());
    }
}
