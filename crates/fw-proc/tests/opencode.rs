//! The generated opencode plugin, run inside opencode itself with no model:
//! `opencode debug config` loads plugins, and a probe plugin drives ours
//! through one session's events with a fake client. Skipped when `opencode`
//! is not on PATH.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use fw_proc::harness::{Harness, Opencode};
use serde_json::{Value, json};

#[test]
fn the_plugin_runs_in_opencode() {
    if Command::new("opencode").arg("--version").output().is_err() {
        eprintln!("skipped: opencode is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (slot, home) = (dir.path().join("slot"), dir.path().join("home"));
    std::fs::create_dir_all(&slot).unwrap();
    let log = dir.path().join("hooks.log");
    // A stand-in for `fw hook`: logs each call, blocks the first turn end.
    let fw = dir.path().join("fw");
    let blocked = dir.path().join("blocked");
    std::fs::write(
        &fw,
        format!(
            "#!/bin/sh\npayload=$(cat)\nprintf '%s %s\\n' \"$2\" \"$payload\" >> {log}\n\
             if [ \"$2\" = turn-end ] && [ ! -e {blocked} ]; then touch {blocked}; \
             echo '{{\"decision\":\"block\",\"reason\":\"NUDGE\"}}'; else echo '{{}}'; fi\n",
            log = log.display(),
            blocked = blocked.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fw, std::fs::Permissions::from_mode(0o755)).unwrap();
    Opencode {
        bin: "opencode".into(),
    }
    .install_hooks(&slot, &fw)
    .unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/opencode");
    std::fs::copy(fixtures.join("probe.ts"), slot.join(".fw/probe.ts")).unwrap();
    std::fs::write(
        slot.join(".fw/probe.json"),
        r#"{"autoupdate": false, "plugin": ["./probe.ts"]}"#,
    )
    .unwrap();
    let out = dir.path().join("sent.json");
    let run = Command::new("opencode")
        .args(["debug", "config"])
        .current_dir(&slot)
        .env("OPENCODE_CONFIG", ".fw/probe.json")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("FW_PROBE_OUT", &out)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let sent: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert_eq!(
        sent,
        json!([{"path": {"id": "ses_root"}, "body": {
            "agent": "build",
            "model": {"providerID": "p", "modelID": "m"},
            "parts": [{"type": "text", "text": "NUDGE"}],
        }}]),
        "a blocked turn end goes on with the reason, on the turn's agent and model"
    );
    let calls: Vec<(String, Value)> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| {
            let (event, payload) = l.split_once(' ').unwrap();
            (event.to_string(), serde_json::from_str(payload).unwrap())
        })
        .collect();
    let events: Vec<&str> = calls.iter().map(|(e, _)| e.as_str()).collect();
    // Only the root session reports; after the error, two idles stay quiet
    // until the session is busy again.
    assert_eq!(
        events,
        [
            "tool-end", "turn-end", "retry", "failure", "compact", "turn-end"
        ]
    );
    assert_eq!(
        calls[0].1,
        json!({"sessionID": "ses_root", "tool_name": "bash"})
    );
    assert_eq!(
        calls[1].1,
        json!({"sessionID": "ses_root", "tokens_in": 7, "tokens_out": 3, "calls": 1})
    );
    assert_eq!(
        calls[2].1["message"],
        "Free usage exceeded, subscribe to Go"
    );
    let failure = &calls[3].1;
    assert_eq!(failure["error"]["data"]["statusCode"], 429);
    let reset = failure["reset_at"].as_u64().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        reset > now + 50_000 && reset <= now + 60_000,
        "{reset} vs {now}"
    );
    assert_eq!(calls[5].1["tokens_in"], 0);
}

/// The last rule of an agent's permission list that applies to `perm` for
/// any path (opencode takes the last match).
fn last_rule<'a>(rules: &'a [Value], perm: &str) -> &'a str {
    rules
        .iter()
        .rfind(|r| (r["permission"] == perm || r["permission"] == "*") && r["pattern"] == "*")
        .and_then(|r| r["action"].as_str())
        .unwrap_or("none")
}

/// The generated configs, as opencode resolves them for its build agent:
/// nothing is left to ask a person (no question tool, no permission prompt),
/// and edits off drops the editing tools.
#[test]
fn the_config_leaves_nothing_to_ask() {
    if Command::new("opencode").arg("--version").output().is_err() {
        eprintln!("skipped: opencode is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (slot, home) = (dir.path().join("slot"), dir.path().join("home"));
    std::fs::create_dir_all(&slot).unwrap();
    Opencode {
        bin: "opencode".into(),
    }
    .install_hooks(&slot, Path::new("/bin/true"))
    .unwrap();
    for (config, edits) in [
        (".fw/opencode.json", true),
        (".fw/opencode-edits-off.json", false),
    ] {
        let run = Command::new("opencode")
            .args(["debug", "agent", "build"])
            .current_dir(&slot)
            .env("OPENCODE_CONFIG", config)
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        let agent: Value = serde_json::from_slice(&run.stdout).unwrap();
        let rules = agent["permission"].as_array().unwrap();
        for perm in [
            "question",
            "doom_loop",
            "external_directory",
            "plan_enter",
            "skill",
            "webfetch",
            "bash",
            "read",
            "edit",
        ] {
            assert_ne!(last_rule(rules, perm), "ask", "{config}: {perm} asks");
        }
        // Every rule that asks (`.env` reads among them) comes before the
        // deny-all that overrides it.
        let last = |f: &dyn Fn(&Value) -> bool| rules.iter().rposition(f);
        assert!(
            last(&|r| r["action"] == "ask")
                < last(&|r| r["permission"] == "*" && r["action"] == "deny"),
            "{config}: a rule still asks"
        );
        let tools = &agent["tools"];
        assert_eq!(tools["question"], false, "{config}");
        assert_eq!(tools["skill"], false, "{config}");
        assert_eq!(
            (&tools["bash"], &tools["read"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(tools["edit"], edits, "{config}");
        assert_eq!(tools["write"], edits, "{config}");
        let outside = format!("{}/*", dir.path().canonicalize().unwrap().display());
        assert!(
            rules.iter().any(|r| r["permission"] == "external_directory"
                && r["pattern"] == outside.as_str()
                && r["action"] == "allow"),
            "{config}: the sibling folder is readable"
        );
    }
}
