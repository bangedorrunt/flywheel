//! The lean gate build environment: a target folder per slot (binaries never
//! mix), one build folder shared by all slots, no incremental data and no
//! debuginfo. On nightly, `-Zfine-grain-locking` lets slots build into the
//! shared folder at once; without it cargo's lock makes them take turns.

use std::path::Path;
use std::process::Command;

use crate::Result;

/// Whether the toolchain that `dir` resolves to (rust-toolchain.toml
/// included) is nightly.
pub fn nightly(dir: &Path) -> bool {
    Command::new("rustc")
        .arg("-V")
        .current_dir(dir)
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("nightly"))
}

/// The environment variables a gate build runs with.
pub fn lean(target_dir: &Path, build_dir: &Path, nightly: bool) -> Vec<(String, String)> {
    let mut vars = vec![
        ("CARGO_TARGET_DIR", target_dir.display().to_string()),
        ("CARGO_BUILD_BUILD_DIR", build_dir.display().to_string()),
        ("CARGO_INCREMENTAL", "0".into()),
        ("CARGO_PROFILE_DEV_DEBUG", "0".into()),
        ("CARGO_PROFILE_TEST_DEBUG", "0".into()),
    ];
    if nightly {
        vars.push(("CARGO_UNSTABLE_FINE_GRAIN_LOCKING", "true".into()));
    }
    vars.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Bytes under `dir` (0 when missing); symlinks are not followed.
pub fn build_dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => build_dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Empties `dir` when it holds more than `cap` bytes; returns whether it did.
/// Call only while no gate builds.
pub fn wipe_if_over(dir: &Path, cap: u64) -> Result<bool> {
    if build_dir_size(dir) <= cap {
        return Ok(false);
    }
    std::fs::remove_dir_all(dir)?;
    std::fs::create_dir_all(dir)?;
    Ok(true)
}
