// governed-by: ADR-0010 D0 (bd-aucr) — Wave A.0 gate.
//! One live WorkspaceModel; poll_mail_digests deleted as wake/Msg producer.
//! Digest *rendering* (MailDigest struct, `__mail-digest` leaf) may remain as
//! a Cmd consumer of already-classified rows — only the durable producer dies.
//!
//! Test names: adr0010_d0_* — filtered by `mbx +nightly-aarch64-apple-darwin test adr0010_d0`.

const DURABLE: &str = include_str!("../src/durable.rs");

/// "main.rs" as it exists after the cmd/ eviction: main.rs plus every
/// src/cmd/*.rs file. The eviction moved handler bodies there, so a tripwire
/// that used to grep main.rs must see their new home, but it must NOT pull in
/// unrelated modules (workspace.rs, durable.rs) and change the per-file rules.
fn crate_source() -> String {
    fn visit(dir: &std::path::Path, out: &mut String) {
        let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .expect("src readable")
            .map(|e| e.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                visit(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push_str(&std::fs::read_to_string(&path).expect("read src"));
                out.push('\n');
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = std::fs::read_to_string(src.join("main.rs")).expect("main.rs");
    out.push('\n');
    visit(&src.join("cmd"), &mut out);
    out
}

/// D0 producer deletion: no durable `poll_mail_digests` definition and no
/// leaf registration. A registered leaf is an available Msg producer even
/// when the live loop stops calling it (GS-030 only removed the call site).
#[test]
fn adr0010_d0_digest_producer_deleted() {
    assert!(
        !DURABLE.contains("async fn poll_mail_digests"),
        "D0 (bd-aucr): poll_mail_digests still defined as wake producer in durable.rs — delete it"
    );
    assert!(
        !DURABLE.contains("register(poll_mail_digests)"),
        "D0 (bd-aucr): poll_mail_digests still registered in durable.rs — delete the registration"
    );
    assert!(
        !DURABLE.contains("struct MailDigestArgs"),
        "D0 (bd-aucr): MailDigestArgs survives its only consumer — delete it with the producer"
    );
}

/// D0 one Model: every `WorkspaceModel::default()` site in the live files is
/// the single doorbell owner, a replay fold, a throwaway fold, or a test.
/// Anything else is a second live owner and fails.
#[test]
fn adr0010_d0_one_live_workspace_model() {
    check_file("durable.rs", DURABLE);
    check_file("main.rs", &crate_source());
}

fn check_file(name: &str, src: &str) {
    let needle = "WorkspaceModel::default()";
    let lines: Vec<&str> = src.lines().collect();
    let mut cur_fn = "<top>".to_string();
    let mut cur_test = false;
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if let Some(fn_name) = fn_def_name(t) {
            cur_fn = fn_name;
            let from = idx.saturating_sub(4);
            cur_test = lines[from..idx]
                .iter()
                .any(|a| a.trim() == "#[test]" || a.trim().ends_with("::test]"));
        }
        if !line.contains(needle) {
            continue;
        }
        let allowed = cur_test
            || cur_fn == "tick_loop_owner"
            || (name == "main.rs" && cur_fn == "cmd_internal_doorbell")
            || (name == "main.rs" && cur_fn == "cmd_doorbell_why")
            || (name == "main.rs" && cur_fn == "cmd_doorbell_afk")
            || (name == "main.rs" && cur_fn == "cmd_reclassify");
        assert!(
            allowed,
            "D0 (bd-aucr): {name}:{} live WorkspaceModel::default() inside fn {cur_fn} — \
             second live owner (allowed: tick_loop_owner, cmd_internal_doorbell, \
             cmd_doorbell_why/cmd_doorbell_afk replay, cmd_reclassify throwaway, tests)",
            idx + 1
        );
    }
}

/// Name the function defined by a trimmed line, if it defines one.
fn fn_def_name(t: &str) -> Option<String> {
    let t = t
        .strip_prefix("pub(crate) ")
        .or_else(|| t.strip_prefix("pub(super) "))
        .or_else(|| t.strip_prefix("pub "))
        .unwrap_or(t);
    let rest = t
        .strip_prefix("async fn ")
        .or_else(|| t.strip_prefix("fn "))?;
    Some(rest.chars().take_while(|c| *c != '(').collect())
}
