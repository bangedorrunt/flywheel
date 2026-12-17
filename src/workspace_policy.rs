// governed-by: ADR-0016
//! Configuration values used by the pure workspace reducer.
//!
//! `WorkspacePolicy` is data inside the model. The reducer reads it without
//! touching process state; the environment adapter is called only at an
//! effect boundary when a live host is constructed.

use serde::{Deserialize, Serialize};

use crate::workspace::{DIGEST_INTERVAL_DEFAULT_SECS, DIGEST_THRESHOLD_DEFAULT};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePolicy {
    pub digest_interval_secs: u64,
    pub digest_threshold: usize,
}

impl Default for WorkspacePolicy {
    fn default() -> Self {
        Self {
            digest_interval_secs: DIGEST_INTERVAL_DEFAULT_SECS,
            digest_threshold: DIGEST_THRESHOLD_DEFAULT,
        }
    }
}

impl WorkspacePolicy {
    /// Resolve host configuration once, before the policy enters the model.
    /// Invalid, zero, or absent values keep the deterministic defaults.
    pub fn from_environment() -> Self {
        let default = Self::default();
        Self {
            digest_interval_secs: positive_u64(
                "FLYWHEEL_DIGEST_SECS",
                default.digest_interval_secs,
            ),
            digest_threshold: positive_usize("FLYWHEEL_DIGEST_THRESHOLD", default.digest_threshold),
        }
    }
}

fn positive_u64(name: &str, fallback: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

fn positive_usize(name: &str, fallback: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_deterministic_and_nonzero() {
        let policy = WorkspacePolicy::default();
        assert_eq!(policy.digest_interval_secs, DIGEST_INTERVAL_DEFAULT_SECS);
        assert!(policy.digest_threshold > 0);
    }
}
