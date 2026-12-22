//! End to end on real processes: a temp cargo repo, `fw serve` with 2
//! headless slots and stub crews for a two-task Weave plan. The conductor is
//! killed mid-run and restarted; it adopts the live crew and finishes, both
//! tasks merge, the batch proof moves main, and no task got a second process.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use flywheel_test_sandbox::TestSandbox;
use serde_json::{Value, json};

const FW: &str = env!("CARGO_BIN_EXE_fw");

struct Run {
    sandbox: TestSandbox,
    root: PathBuf,
}

impl Run {
    fn cmd(&self, program: &str) -> Command {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut cmd = self.sandbox.command(program);
        cmd.env("PATH", self.sandbox.path_env())
            .env(
                "RUSTUP_HOME",
                std::env::var("RUSTUP_HOME").unwrap_or_else(|_| format!("{home}/.rustup")),
            )
            .env(
                "CARGO_HOME",
                std::env::var("CARGO_HOME").unwrap_or_else(|_| format!("{home}/.cargo")),
            )
            .current_dir(&self.root);
        cmd
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self
            .cmd("git")
            .arg("-C")
            .arg(self.root.join("repo"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn fw(&self, args: &[&str]) -> Output {
        self.cmd(FW)
            .arg("--config")
            .arg(self.root.join("fw.toml"))
            .args(args)
            .output()
            .unwrap()
    }

    fn conductor(&self, log: &str) -> Child {
        let log = std::fs::File::create(self.root.join(log)).unwrap();
        self.cmd(FW)
            .arg("--config")
            .arg(self.root.join("fw.toml"))
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap()
    }

    fn status(&self) -> Option<Value> {
        let out = self.fw(&["status", "--json"]);
        out.status
            .success()
            .then(|| serde_json::from_slice(&out.stdout).unwrap())
    }

    fn wait(&self, what: &str, secs: u64, mut ok: impl FnMut(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(s) = self.status()
                && ok(&s)
            {
                return s;
            }
            if Instant::now() > deadline {
                let logs = ["fw-1.log", "fw-2.log"]
                    .map(|l| std::fs::read_to_string(self.root.join(l)).unwrap_or_default());
                panic!(
                    "timed out waiting for {what}: {:?}\nlogs: {logs:?}",
                    self.status()
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A stub turn that adds an integration test file and commits it, then
/// reports done (after `pause` seconds, a window to kill the conductor).
fn script(task: &str, pause: u32) -> String {
    let test = format!("#[test]\\nfn {task}() {{ assert_eq!(tiny::one(), 1); }}\\n");
    json!({"turns": [{
        "run": [
            format!("sleep {pause}"),
            "mkdir -p tests".to_string(),
            format!("printf '{test}' > tests/{task}.rs"),
            format!("git add tests/{task}.rs"),
            format!("git commit -qm 'add {task}'"),
        ],
        "then": {"done": {"summary": task, "tokens_in": 11, "tokens_out": 5}},
    }]})
    .to_string()
}

fn setup() -> Run {
    let sandbox = TestSandbox::new();
    let root = sandbox.root().join("work");
    let run = Run { root, sandbox };
    let repo = run.root.join("repo");
    write(
        &repo.join("Cargo.toml"),
        "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo.join("src/lib.rs"),
        "pub fn one() -> u32 { 1 }\n\n#[test]\nfn one_is_one() { assert_eq!(one(), 1); }\n",
    );
    write(&repo.join(".gitignore"), "/target\n/Cargo.lock\n");
    run.git(&["init", "-q", "-b", "main"]);
    run.git(&["config", "user.name", "fw-test"]);
    run.git(&["config", "user.email", "fw-test@example.com"]);
    run.git(&["add", "."]);
    run.git(&["commit", "-qm", "init"]);
    write(
        &run.root.join("fw.toml"),
        "slots = 2\npane = \"headless\"\nverify = \"cargo test\"\nproof = \"cargo test\"\ngate_timeout = 300\n\
         [[repo]]\nname = \"tiny\"\npath = \"repo\"\n[roles]\nbuild = [\"stub:scripts/{task}.json\"]\n",
    );
    write(&run.root.join("scripts/a.json"), &script("a", 0));
    write(&run.root.join("scripts/b.json"), &script("b", 6));
    write(
        &run.root.join("plan.weave"),
        "plan smoke\nstage 1\n  task a touches tests/a.rs\n  task b touches tests/b.rs\n",
    );
    write(
        &run.root.join("a.md"),
        "Add an integration test for one().\n",
    );
    run
}

#[test]
fn two_tasks_merge_across_a_conductor_restart() {
    let run = setup();
    let mut first = run.conductor("fw-1.log");
    run.wait("the conductor", 30, |_| true);
    let cyclic = run.root.join("cyclic.weave");
    write(
        &cyclic,
        "plan c\nstage 1\n  task x after y touches x\n  task y after x touches y\n",
    );
    let refused = run.fw(&["plan", cyclic.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("wait on each other"));
    let added = run.fw(&["plan", "plan.weave"]);
    assert!(added.status.success(), "{added:?}");

    // Kill the conductor while b's crew is mid-turn.
    run.wait("b's crew to start", 60, |s| s["tasks"][1]["pid"].is_u64());
    first.kill().unwrap();
    first.wait().unwrap();
    let mut second = run.conductor("fw-2.log");
    let done = run.wait("both tasks on main", 240, |s| {
        s["finished"] == true && s["green"] == 2
    });
    for t in done["tasks"].as_array().unwrap() {
        assert_eq!(t["phase"], "Done", "{t}");
        assert_eq!(t["launches"], 1, "a second process for {t}");
        assert_eq!(t["attempts"], 0, "{t}");
    }
    assert_eq!(done["tasks"][0]["tokens_in"], 11);

    // Main moved to the proven commits, each with a passing gate record.
    let commits = run.git(&["rev-list", "main", "^main~2"]);
    assert_eq!(run.git(&["show", "main:tests/b.rs"]).lines().count(), 2);
    let db = rusqlite::Connection::open(run.root.join(".fw/fw.db")).unwrap();
    for sha in commits.lines() {
        let passed: i64 = db
            .query_row(
                "SELECT count(*) FROM gates WHERE sha = ?1 AND pass = 1",
                [sha],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(passed, 1, "commit {sha} on main has no gate record");
    }
    // The restart adopted b's live crew rather than relaunching it.
    let restart: String = db
        .query_row(
            "SELECT json FROM events WHERE json LIKE '%Restart%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let restart: Value = serde_json::from_str(&restart).unwrap();
    assert!(
        restart["Restart"]["running"]
            .as_array()
            .unwrap()
            .contains(&json!(1)),
        "{restart}"
    );
    let rows: Vec<(String, String, String)> = db
        .prepare("SELECT task, harness, outcome FROM results")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for task in ["a", "b"] {
        assert!(
            rows.iter()
                .any(|r| r.0 == task && r.1 == "stub" && r.2 == "green"),
            "{rows:?}"
        );
    }
    assert!(run.fw(&["stop"]).status.success());
    second.wait().unwrap();
}

/// A path dependency on a sibling repo that fw.toml does not list: slots
/// could not load the workspace, so `fw doctor` fails on it and `fw serve`
/// refuses to start, naming the dependency and the fix.
#[test]
fn a_path_dependency_outside_the_slots_is_refused() {
    let run = setup();
    write(
        &run.root.join("repo/Cargo.toml"),
        "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ntoron-core = { path = \"../toron/crates/toron-core\" }\n",
    );
    run.git(&["commit", "-qam", "depend on toron"]);
    let doctor = run.fw(&["doctor"]);
    let text = String::from_utf8_lossy(&doctor.stdout);
    assert_eq!(doctor.status.code(), Some(1), "{text}");
    assert!(
        text.contains(
            "FAIL tiny/Cargo.toml: path dependency `toron-core` = \"../toron/crates/toron-core\" resolves outside the slot"
        ),
        "{text}"
    );
    let out = run.fw(&["serve"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        err.contains("`toron-core`") && err.contains("[[repo]]"),
        "{err}"
    );
    assert!(!run.root.join(".fw/fw.sock").exists());
}
