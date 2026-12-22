//! The rebase-conflict path on real processes: a temp cargo repo, `fw serve`
//! with 2 headless slots and stub crews for two tasks that each create the
//! same new file.
//!
//! This documents the untracked-file claim gap: a task's path claim is its
//! `touches` globs expanded against tracked files when the plan is added, so
//! a glob naming a file nobody has created yet claims nothing. Both tasks
//! therefore start side by side, both add `tests/shared.rs`, and the second
//! to gate hits an add/add conflict rebasing onto `fw/next`. Claims cannot
//! serialize what they cannot see; the conflict path is what catches it.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use flywheel_test_sandbox::TestSandbox;
use rusqlite::Connection;
use serde_json::{Value, json};

const FW: &str = env!("CARGO_BIN_EXE_fw");

struct Fw {
    sandbox: TestSandbox,
    root: PathBuf,
    conductor: Option<Child>,
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

impl Fw {
    fn new(plan: &str) -> Fw {
        let sandbox = TestSandbox::new();
        let root = sandbox.root().join("work");
        let fw = Fw {
            root,
            sandbox,
            conductor: None,
        };
        for dir in ["flags", "seen"] {
            std::fs::create_dir_all(fw.root.join(dir)).unwrap();
        }
        let repo = fw.root.join("repo");
        write(
            &repo.join("Cargo.toml"),
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            &repo.join("src/lib.rs"),
            "pub fn one() -> u32 { 1 }\n\n#[test]\nfn one_is_one() { assert_eq!(one(), 1); }\n",
        );
        write(&repo.join(".gitignore"), "/target\n/Cargo.lock\n");
        fw.git(&["init", "-q", "-b", "main"]);
        fw.git(&["config", "user.name", "fw-test"]);
        fw.git(&["config", "user.email", "fw-test@example.com"]);
        fw.git(&["add", "."]);
        fw.git(&["commit", "-qm", "init"]);
        write(
            &fw.root.join("fw.toml"),
            "slots = 2\npane = \"headless\"\nverify = \"cargo test\"\nproof = \"cargo test\"\n\
             gate_timeout = 300\n\
             [[repo]]\nname = \"tiny\"\npath = \"repo\"\n\
             [roles]\nbuild = [\"stub:scripts/{task}.json\"]\n",
        );
        write(&fw.root.join("plan.weave"), plan);
        fw
    }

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

    fn ok(&self, args: &[&str]) {
        let out = self.fw(args);
        assert!(
            out.status.success(),
            "fw {args:?}: {out:?}\n{}",
            self.logs()
        );
    }

    fn script(&self, task: &str, script: &Value) {
        write(
            &self.root.join(format!("scripts/{task}.json")),
            &script.to_string(),
        );
    }

    fn flag(&self, name: &str) -> String {
        self.root.join("flags").join(name).display().to_string()
    }

    fn touch(&self, name: &str) {
        write(Path::new(&self.flag(name)), "");
    }

    /// A command that waits for a flag the test sets.
    fn wait_flag(&self, name: &str) -> String {
        format!("while [ ! -e {} ]; do sleep 0.1; done", self.flag(name))
    }

    fn seen_path(&self, name: &str) -> PathBuf {
        self.root.join("seen").join(name)
    }

    fn seen(&self, name: &str) -> String {
        std::fs::read_to_string(self.seen_path(name)).unwrap_or_default()
    }

    /// A command that appends the resume notes to `seen/<name>`.
    fn log_resume(&self, name: &str) -> String {
        format!("cat .fw/resume.md >> {}", self.seen_path(name).display())
    }

    fn start(&mut self) {
        let log = std::fs::File::create(self.root.join("fw.log")).unwrap();
        let child = self
            .cmd(FW)
            .arg("--config")
            .arg(self.root.join("fw.toml"))
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.conductor = Some(child);
        self.wait("the conductor", 30, |_| true);
    }

    fn stop(&mut self) {
        self.ok(&["stop"]);
        self.conductor.take().unwrap().wait().unwrap();
    }

    fn status(&self) -> Option<Value> {
        let out = self.fw(&["status", "--json"]);
        out.status
            .success()
            .then(|| serde_json::from_slice(&out.stdout).unwrap())
    }

    fn logs(&self) -> String {
        let mut out = format!(
            "--- fw.log\n{}\n",
            std::fs::read_to_string(self.root.join("fw.log")).unwrap_or_default()
        );
        if let Ok(dir) = std::fs::read_dir(self.root.join(".fw/logs")) {
            for e in dir.flatten() {
                out.push_str(&format!(
                    "--- {}\n{}\n",
                    e.file_name().to_string_lossy(),
                    std::fs::read_to_string(e.path()).unwrap_or_default()
                ));
            }
        }
        out
    }

    fn wait(&self, what: &str, secs: u64, mut ok: impl FnMut(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(s) = self.status()
                && ok(&s)
            {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:#?}\nmessages: {:#?}\n{}",
                self.status(),
                self.messages(),
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn db(&self) -> Connection {
        let db = Connection::open(self.root.join(".fw/fw.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db
    }

    /// (task, outcome, reason) of every result row, oldest first.
    fn results(&self) -> Vec<(String, String, String)> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT task, outcome, reason FROM results ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// (to, body) of every message, oldest first.
    fn messages(&self) -> Vec<(String, String)> {
        let Ok(db) = Connection::open(self.root.join(".fw/fw.db")) else {
            return Vec::new();
        };
        let Ok(mut stmt) = db.prepare(r#"SELECT "to", body FROM messages ORDER BY id"#) else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn events(&self) -> Vec<Value> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT json FROM events ORDER BY seq").unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|j| serde_json::from_str(&j.unwrap()).unwrap())
            .collect()
    }
}

impl Drop for Fw {
    fn drop(&mut self) {
        if let Some(mut c) = self.conductor.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Every process of this sandbox: crews carry FW_STATE, the rest name
        // the sandbox on their command line.
        let root = self.sandbox.root().display().to_string();
        for (pid, cmdline) in procs() {
            let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            let env = String::from_utf8_lossy(&env);
            if cmdline.iter().any(|a| a.contains(&root)) || env.contains(&root) {
                // SAFETY: signals to this test's own processes and groups.
                unsafe {
                    if libc::getpgid(pid) == pid {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// Every process: pid and argv.
fn procs() -> Vec<(i32, Vec<String>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let args = raw
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        out.push((pid, args));
    }
    out
}

/// Writes `tests/shared.rs` holding one test named `name`.
fn shared(name: &str) -> String {
    format!(
        "mkdir -p tests && printf '%s\\n' '#[test]' 'fn {name}() {{ assert_eq!(tiny::one(), 1); }}' > tests/shared.rs"
    )
}

fn commit(msg: &str) -> String {
    format!("git add -A && git commit -qm '{msg}'")
}

fn done(task: &str) -> Value {
    json!({"done": {"summary": task, "tokens_in": 11, "tokens_out": 5}})
}

fn turn(run: &[String], then: Value) -> Value {
    json!({"run": run, "then": then})
}

fn task<'a>(status: &'a Value, id: &str) -> &'a Value {
    status["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap_or_else(|| panic!("no task {id} in {status}"))
}

/// Both tasks claim `tests/shared*.rs` by different globs; neither matches a
/// tracked file, so both start at once. `a` merges first; `b`'s rebase onto
/// `fw/next` conflicts on `tests/shared.rs`. Its crew resumes in the same
/// session, attempts untouched, with the file named in its prompt; it keeps
/// the conflict, and past the conflict bound the task blocks with a captain
/// notice.
#[test]
fn a_rebase_conflict_resumes_the_session_then_blocks() {
    let mut fw = Fw::new(
        "plan conflict\nstage 1\n  task a touches tests/sha*.rs review never\n  \
         task b touches tests/*red.rs review never\n",
    );
    fw.script(
        "a",
        &json!({"turns": [turn(&[shared("from_a"), commit("a adds shared")], done("a"))]}),
    );
    // b commits its own `tests/shared.rs` once a is on fw/next, then keeps
    // the conflict: each resumed turn reports done with nothing resolved.
    fw.script(
        "b",
        &json!({"turns": [
            turn(&[fw.wait_flag("a-merged"), shared("from_b"), commit("b adds shared")], done("b")),
            turn(&[fw.log_resume("b2")], done("b")),
            turn(&[fw.log_resume("b3")], done("b")),
        ]}),
    );
    fw.start();
    fw.ok(&["plan", "plan.weave"]);

    // The claim gap: both run side by side.
    let s = fw.wait("both crews to start", 60, |s| {
        task(s, "a")["pid"].is_u64() && task(s, "b")["pid"].is_u64()
    });
    let session = task(&s, "b")["session"].as_str().unwrap().to_string();
    fw.wait("a merged", 240, |s| {
        matches!(task(s, "a")["phase"].as_str(), Some("Merged" | "Done"))
    });
    fw.touch("a-merged");

    let s = fw.wait("every task finished", 300, |s| s["finished"] == true);
    let (a, b) = (task(&s, "a"), task(&s, "b"));
    assert_eq!(a["phase"], "Done", "{s:#}");
    assert_eq!(b["phase"], "Blocked", "{s:#}\n{}", fw.logs());
    // Conflicts cost no attempt and keep the session: resumed, never restarted.
    assert_eq!(b["attempts"], 0, "{b}");
    assert_eq!(b["launches"], 3, "{b}");
    assert_eq!(b["session"].as_str(), Some(session.as_str()), "{b}");

    // Each resumed turn's prompt (.fw/resume.md) names the conflicting file.
    for n in ["b2", "b3"] {
        let seen = fw.seen(n);
        assert!(seen.contains("tests/shared.rs"), "prompt of {n}: {seen}");
    }

    // Three conflicts, one result row each naming the file; the third is
    // past the bound and blocks.
    let conflicts: Vec<_> = fw.results().into_iter().filter(|r| r.0 == "b").collect();
    assert_eq!(conflicts.len(), 3, "{conflicts:#?}");
    for r in &conflicts {
        assert_eq!(
            (r.1.as_str(), r.2.as_str()),
            ("conflict", "tests/shared.rs")
        );
    }
    let rebase = fw
        .events()
        .into_iter()
        .filter(|e| e.get("RebaseConflict").is_some())
        .count();
    assert_eq!(rebase, 3);
    assert!(
        fw.messages().iter().any(|(to, body)| to == "captain"
            && body == "Task `b` blocked: it kept conflicting with fw/next."),
        "{:#?}",
        fw.messages()
    );
    // Main holds a's file, never b's.
    assert!(fw.git(&["show", "main:tests/shared.rs"]).contains("from_a"));
    fw.stop();
}
