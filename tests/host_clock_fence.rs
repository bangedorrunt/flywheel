// governed-by: ADR-0035

//! Host-clock fence (bd-y5dvc.8). Long-running flywheel hosts read time only
//! through a held clock or a value passed by their caller. Test items are
//! hidden per item, not to EOF, so a cfg(test) fn cannot hide production code.

use std::path::Path;

const FILES: &[&str] = &[
    "src/supervisor_host.rs",
    "src/durable.rs",
    "src/durable_body.rs",
    "src/workspace.rs",
    "src/doorbell_host.rs",
    "src/doorbell.rs",
    "src/cmd/doorbell.rs",
    "src/mail.rs",
    "src/cmd/captain.rs",
    "src/coalition.rs",
    "src/cron.rs",
];

const NEEDLES: &[&str] = &[
    "SystemTime::now",
    "std::time::Instant::now",
    "Instant::now",
    "Utc::now",
    "Local::now",
    "Timestamp::now(",
    "unix_now(",
    "doorbell_now_unix(",
    "now_micros(",
    "now_us(",
    "now_us_micros(",
    "unix_ms(",
    "SystemClock.",
    "&SystemClock",
];

const WRAPPERS: &[&str] = &[
    "unix_now(",
    "doorbell_now_unix(",
    "now_micros(",
    "now_us(",
    "now_us_micros(",
    "unix_ms(",
];

/// (file, needle, exact production count, reason from the law's OUT list).
/// A stale count fails the fence just like a missing one.
const ALLOW: &[(&str, &str, usize, &str)] = &[
    (
        "crates/doorbell-rt/src/file_host.rs",
        "std::time::Instant::now",
        2,
        "latency/observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/file_host.rs",
        "SystemTime::now",
        2,
        "process edge or observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/file_host.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "crates/doorbell-rt/src/watchbeat.rs",
        "unix_now(",
        1,
        "edge helper definition or caller (OUT)",
    ),
    (
        "crates/doorbell-rt/src/watchbeat.rs",
        "Instant::now",
        1,
        "latency/observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/wake_brain.rs",
        "Instant::now",
        1,
        "latency/observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/store.rs",
        "Utc::now",
        3,
        "human stamp / process edge (OUT)",
    ),
    (
        "crates/doorbell-rt/src/store.rs",
        "std::time::Instant::now",
        2,
        "latency/observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/lease.rs",
        "unix_now(",
        1,
        "edge helper definition or caller (OUT)",
    ),
    (
        "crates/doorbell-rt/src/lease.rs",
        "SystemTime::now",
        1,
        "process edge or observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/lease.rs",
        "std::time::Instant::now",
        2,
        "latency/observation timer (OUT)",
    ),
    (
        "crates/doorbell-rt/src/brain.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "crates/doorbell-rt/src/pollers.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/supervisor_host.rs",
        "std::time::Instant::now",
        3,
        "latency/observation timer (OUT)",
    ),
    (
        "src/supervisor_host.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/durable_body.rs",
        "unix_ms(",
        1,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/durable_body.rs",
        "SystemTime::now",
        1,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/workspace.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/doorbell_host.rs",
        "now_us(",
        4,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/doorbell_host.rs",
        "SystemTime::now",
        2,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/doorbell_host.rs",
        "unix_now(",
        5,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/doorbell_host.rs",
        "now_micros(",
        3,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/doorbell_host.rs",
        "Utc::now",
        3,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/doorbell.rs",
        "std::time::Instant::now",
        2,
        "latency/observation timer (OUT)",
    ),
    (
        "src/doorbell.rs",
        "unix_now(",
        3,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/doorbell.rs",
        "SystemTime::now",
        3,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/doorbell.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/doorbell.rs",
        "now_micros(",
        2,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/cmd/doorbell.rs",
        "doorbell_now_unix(",
        12,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/cmd/doorbell.rs",
        "unix_now(",
        2,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/cmd/doorbell.rs",
        "Utc::now",
        3,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/cmd/doorbell.rs",
        "SystemTime::now",
        4,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/cmd/doorbell.rs",
        "now_micros(",
        1,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/mail.rs",
        "SystemTime::now",
        2,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/coalition.rs",
        "Timestamp::now(",
        1,
        "one-shot process edge stamp (OUT)",
    ),
    (
        "src/coalition.rs",
        "SystemTime::now",
        1,
        "process edge or observation timer (OUT)",
    ),
    (
        "src/cron.rs",
        "Utc::now",
        1,
        "human stamp / process edge (OUT)",
    ),
    (
        "src/cron.rs",
        "unix_ms(",
        2,
        "edge helper definition or caller (OUT)",
    ),
    (
        "src/cron.rs",
        "SystemTime::now",
        1,
        "process edge or observation timer (OUT)",
    ),
];

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("flywheel root")
}

fn brace_delta(line: &str) -> i32 {
    let chars: Vec<char> = line.chars().collect();
    let mut delta = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_str && c == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = !in_str;
            i += 1;
            continue;
        }
        if !in_str && c == '/' && chars.get(i + 1) == Some(&'/') {
            break;
        }
        if !in_str {
            if c == '{' {
                delta += 1;
            } else if c == '}' {
                delta -= 1;
            }
        }
        i += 1;
    }
    delta
}

/// Lines still compiled in production. A cfg(test) attribute hides only its
/// annotated item, so a later production section stays in scope.
fn shipped(src: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = src.lines().collect();
    let mut hidden = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        let is_test_item = t.starts_with("#[cfg(test)]")
            || t.starts_with("#[test]")
            || t.starts_with("#[tokio::test]");
        if !is_test_item && !t.starts_with("#![cfg(test)]") {
            i += 1;
            continue;
        }
        hidden[i] = true;
        if t.starts_with("#![cfg(test)]") {
            hidden[i + 1..].fill(true);
            break;
        }
        let mut j = i + 1;
        while j < lines.len() && lines[j].trim_start().starts_with('#') {
            hidden[j] = true;
            j += 1;
        }
        if j >= lines.len() {
            break;
        }
        if lines[j].trim_end().ends_with(';') {
            hidden[j] = true;
            i = j + 1;
            continue;
        }
        let mut depth = 0i32;
        let mut opened = false;
        let mut k = j;
        while k < lines.len() {
            hidden[k] = true;
            let d = brace_delta(lines[k]);
            depth += d;
            if lines[k].contains('{') {
                opened = true;
            }
            if opened && depth <= 0 {
                break;
            }
            k += 1;
        }
        i = k + 1;
    }
    lines
        .into_iter()
        .enumerate()
        .filter(|(n, _)| !hidden[*n])
        .collect()
}

fn default_clock_value(line: &str) -> bool {
    line.contains("Arc::new(SystemClock)")
}

fn needle_hit(line: &str, needle: &str) -> bool {
    let Some(at) = line.find(needle) else {
        return false;
    };
    if WRAPPERS.contains(&needle) {
        let before = line[..at].trim_end();
        if before.ends_with('.') {
            return false;
        }
    }
    !(needle == "Instant::now"
        && (line.contains("std::time::Instant::now") || line.contains("tokio::time::Instant::now")))
}

fn offenders(
    src: &str,
    file: &str,
    allow: &[(&str, &str, usize, &str)],
) -> Vec<(usize, &'static str)> {
    let mut hits = Vec::new();
    for (n, line) in shipped(src) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || default_clock_value(line) {
            continue;
        }
        for needle in NEEDLES {
            if !needle_hit(line, needle) {
                continue;
            }
            if allow
                .iter()
                .any(|(f, nd, _, _)| *f == file && *nd == *needle)
            {
                continue;
            }
            hits.push((n + 1, *needle));
        }
    }
    hits
}

fn rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn production_hosts_use_injected_clocks() {
    let mut all = Vec::new();
    let root = repo_root();
    let mut files = Vec::new();
    rs_files(&root.join("crates/doorbell-rt/src"), &mut files);
    rs_files(&root.join("crates/doorbell-core/src"), &mut files);
    for rel in FILES {
        files.push(root.join(rel));
    }
    for path in files {
        let label = path
            .strip_prefix(&root)
            .expect("scanned file under repo")
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(&path).expect("read source");
        for (line, needle) in offenders(&src, &label, ALLOW) {
            all.push(format!(
                "{label}:{line}: {needle} — use the injected clock (authority::Clock / Host clock)"
            ));
        }
    }
    assert!(all.is_empty(), "{}", all.join("\n"));
}

#[test]
fn allowlist_counts_are_exact() {
    for (file, needle, expected, _) in ALLOW {
        let src = std::fs::read_to_string(repo_root().join(file)).expect("allowlisted file exists");
        let actual = shipped(&src)
            .iter()
            .filter(|(_, line)| needle_hit(line, needle))
            .count();
        assert_eq!(
            actual, *expected,
            "allowlist count drift: {file} {needle}: expected {expected}, found {actual}"
        );
    }
}

#[test]
fn fence_rules_and_negative_controls() {
    let read = "let n = crate::lease::unix_now();\n";
    assert_eq!(offenders(read, "fixture.rs", &[]), vec![(1, "unix_now(")]);
    let injected = "let n = self.clock.now_micros();\n";
    assert!(offenders(injected, "fixture.rs", &[]).is_empty());
    let hidden =
        "#[cfg(test)]\nfn probe() { let _ = Utc::now(); }\nfn prod() { let _ = Utc::now(); }\n";
    assert_eq!(offenders(hidden, "fixture.rs", &[]), vec![(3, "Utc::now")]);
    let counted: &[(&str, &str, usize, &str)] = &[("fixture.rs", "Utc::now", 2, "edge")];
    assert!(offenders("let a = Utc::now();\n", "fixture.rs", counted).is_empty());
}
