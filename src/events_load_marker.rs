//! bd-events-plugin-pins-5h110: the plugin stamps its pinned build id into the
//! seat stateDir at load. A shared opencode server keeps its first module
//! cached across reinstalls, so a missing or stale marker is a hard failure.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs;
use std::path::Path;

pub fn pinned_rev(root: &Path, name: &str) -> Option<String> {
    let toml = fs::read_to_string(root.join("proof.toml")).ok()?;
    let needle = format!("path = \"../{name}\"");
    let mut lines = toml.lines();
    while let Some(line) = lines.next() {
        if line.trim() == needle {
            return lines
                .find_map(|line| line.trim().strip_prefix("rev = \""))?
                .strip_suffix('"')
                .map(str::to_string);
        }
    }
    None
}

/// Pin the opencode load-marker check must verify against: the unified monorepo.
/// A missing pin is an error; the check must never be skipped silently.
/// bd-events-plugins-uniform-05zl7: the per-adapter `../opencode-mcp-events`
/// checkout is gone, so looking it up returns None and would skip the check.
pub fn opencode_inline_pin(root: &Path) -> Result<String> {
    pinned_rev(root, "mcp-events").ok_or_else(|| {
        anyhow::anyhow!("proof.toml has no ../mcp-events pin; cannot verify opencode load marker")
    })
}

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
    fn pinned_rev_reads_the_opencode_sibling_from_proof_toml() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("proof.toml"),
            "[[sibling]]\npath = \"../opencode-mcp-events\"\nrev = \"abc123\"\n",
        )
        .unwrap();
        assert_eq!(
            pinned_rev(dir.path(), "opencode-mcp-events").as_deref(),
            Some("abc123")
        );
        assert_eq!(pinned_rev(dir.path(), "missing-plugin"), None);
    }

    #[test]
    fn opencode_inline_pin_uses_the_unified_monorepo_pin() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("proof.toml"),
            "[[sibling]]\npath = \"../mcp-events\"\nrev = \"abc123\"\n",
        )
        .unwrap();
        assert_eq!(opencode_inline_pin(dir.path()).unwrap(), "abc123");
    }

    #[test]
    fn opencode_inline_pin_fails_loudly_without_the_pin() {
        // No sibling at all: the check must error, never skip.
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("proof.toml"), "[mutations]\n").unwrap();
        let err = opencode_inline_pin(dir.path()).unwrap_err().to_string();
        assert!(err.contains("../mcp-events"), "{err}");

        // Retired per-adapter sibling only: the old lookup would find this pin
        // and proceed, but the unified checkout has no such directory.
        let old = TempDir::new().unwrap();
        fs::write(
            old.path().join("proof.toml"),
            "[[sibling]]\npath = \"../opencode-mcp-events\"\nrev = \"abc123\"\n",
        )
        .unwrap();
        assert!(opencode_inline_pin(old.path()).is_err());
    }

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
