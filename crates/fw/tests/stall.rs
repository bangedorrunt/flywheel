//! The stall notice on real processes: a temp git repo holding a tiny cargo
//! project, `fw serve` on headless panes, and a stub crew whose turn hangs.
//! The conductor's clock is moved with `fw clock --advance`; the test reads
//! `fw status --json` and the store's messages, never the conductor's
//! insides.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use flywheel_test_sandbox::TestSandbox;
use rusqlite::Connection;
use serde_json::{Value, json};

const FW: &str = env!("CARGO_BIN_EXE_fw");

/// One conductor over one temp repo, with its crew's script.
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
        std::fs::create_dir_all(fw.root.join("seen")).unwrap();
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
        let ladder = (0..3)
            .map(|t| format!("\"stub:scripts/t{t}/{{task}}.json\""))
            .collect::<Vec<_>>()
            .join(", ");
        write(
            &fw.root.join("fw.toml"),
            &format!(
                "slots = 2\npane = \"headless\"\nverify = \"cargo test\"\nproof = 'cargo test'\n\
                 gate_timeout = 300\ncap_wait = 3600\n\
                 [[repo]]\nname = \"tiny\"\npath = \"repo\"\n\
                 [roles]\nbuild = [{ladder}]\nreview = [\"relay:reviewer-haiku\"]\n"
            ),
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

    /// `scripts/t<n>/<task>.json` for every tier.
    fn script(&self, task: &str, script: &Value) {
        for t in 0..3 {
            write(
                &self.root.join(format!("scripts/t{t}/{task}.json")),
                &script.to_string(),
            );
        }
    }

    fn seen_path(&self, name: &str) -> PathBuf {
        self.root.join("seen").join(name)
    }

    fn start(&mut self) {
        assert!(self.conductor.is_none());
        let log = std::fs::File::create(self.root.join("fw-1.log")).unwrap();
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

    fn plan(&self) {
        let out = self.fw(&["plan", "plan.weave"]);
        assert!(out.status.success(), "{out:?}");
    }

    fn status(&self) -> Option<Value> {
        let out = self.fw(&["status", "--json"]);
        out.status
            .success()
            .then(|| serde_json::from_slice(&out.stdout).unwrap())
    }

    fn logs(&self) -> String {
        let mut out = format!(
            "--- fw-1.log\n{}\n",
            std::fs::read_to_string(self.root.join("fw-1.log")).unwrap_or_default()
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

    fn until(&self, what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !ok() {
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

    /// Every message as (to, body).
    fn messages(&self) -> Vec<(String, String)> {
        let Ok(db) = Connection::open(self.root.join(".fw/fw.db")) else {
            return Vec::new();
        };
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let Ok(mut stmt) = db.prepare(r#"SELECT "to", body FROM messages ORDER BY id"#) else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn notices(&self, to: &str) -> Vec<String> {
        self.messages()
            .into_iter()
            .filter(|(t, _)| t == to)
            .map(|(_, b)| b)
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

fn task<'a>(status: &'a Value, id: &str) -> &'a Value {
    status["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .unwrap_or_else(|| panic!("no task {id} in {status}"))
}

/// A crew whose turn neither ends nor reports for 20 minutes gets one
/// `Stalled` notice to the captain: not before 20 minutes, only once after,
/// and the task stays building with no attempt charged.
#[test]
fn a_hung_turn_is_reported_stalled_once() {
    let mut fw = Fw::new("plan stall\nstage 1\n  task s touches tests/s.rs review never\n");
    let hanging = fw.seen_path("s-hanging");
    fw.script(
        "s",
        &json!({"turns": [
            {"run": [format!("touch {}", hanging.display())], "then": "hang"},
        ]}),
    );
    fw.start();
    fw.plan();
    fw.until("the crew's turn to hang", 60, || hanging.exists());

    let stalled = |fw: &Fw| {
        fw.notices("captain")
            .iter()
            .filter(|n| n.contains("Task `s` has worked 20 minutes without ending a turn."))
            .count()
    };
    let building = |fw: &Fw| {
        let s = fw.status().unwrap();
        let t = task(&s, "s");
        assert_eq!(t["phase"], "Building", "task `s`: {t}\n{}", fw.logs());
        assert_eq!(t["attempts"], 0, "task `s`: {t}\n{}", fw.logs());
    };

    // 19 minutes of conductor time (plus the few real seconds since the
    // turn started): no notice yet.
    fw.ok(&["clock", "--advance", "1140"]);
    building(&fw);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stalled(&fw), 0, "stalled early: {:#?}", fw.messages());

    // Past 20 minutes: one notice to the captain.
    fw.ok(&["clock", "--advance", "70"]);
    fw.until("the stall notice", 30, || stalled(&fw) >= 1);
    assert_eq!(stalled(&fw), 1, "{:#?}", fw.messages());
    assert!(
        fw.notices("you").iter().all(|n| !n.contains("20 minutes")),
        "the stall went to you: {:#?}",
        fw.messages()
    );
    building(&fw);

    // Another 20 minutes and more: still exactly one.
    fw.ok(&["clock", "--advance", "1210"]);
    building(&fw);
    std::thread::sleep(Duration::from_millis(500));
    fw.ok(&["clock", "--advance", "1210"]);
    building(&fw);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stalled(&fw), 1, "stalled twice: {:#?}", fw.messages());
    assert!(hanging.exists());

    fw.stop();
}
