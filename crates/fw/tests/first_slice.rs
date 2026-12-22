//! The first slice's pass checks (phase3-design.md "First-slice pass
//! checks"), each on real processes: a temp git repo holding a tiny cargo
//! project, `fw serve` on 2 slots (tmux and rex panes where a check is about
//! panes, headless elsewhere), crews played by the stub harness and a reviewer by
//! the relay harness driven from the test. Every check reads `fw status
//! --json`, the store's tables and the git refs, never the conductor's
//! insides.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flywheel_test_sandbox::TestSandbox;
use rusqlite::Connection;
use serde_json::{Value, json};

const FW: &str = env!("CARGO_BIN_EXE_fw");

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Tmux,
    Rex,
    Headless,
}

impl Pane {
    fn name(self) -> &'static str {
        match self {
            Pane::Tmux => "tmux",
            Pane::Rex => "rex",
            Pane::Headless => "headless",
        }
    }
}

/// The running rex server: the binary on PATH and the server's endpoint, so
/// a sandboxed conductor (whose HOME holds no server) reaches it.
fn rex_server() -> Option<(PathBuf, String)> {
    let bin = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("rex"))
        .find(|p| p.is_file())?;
    let out = Command::new(&bin)
        .args(["--autostart=false", "api", "call", "server.status"])
        .output()
        .ok()?;
    let status: Value = serde_json::from_slice(&out.stdout).ok()?;
    let endpoint = status["listeners"]
        .as_array()?
        .iter()
        .find(|l| l["primary"] == true)?["endpoint"]
        .as_str()?
        .to_string();
    Some((bin, endpoint))
}

/// Whether a rex variant runs: with `REQUIRE_REX=1` a missing rex server
/// fails the test; otherwise it is skipped with a line.
fn rex_or_skip(test: &str) -> bool {
    if rex_server().is_some() {
        return true;
    }
    assert!(
        std::env::var("REQUIRE_REX").as_deref() != Ok("1"),
        "REQUIRE_REX=1 but no rex server answers"
    );
    println!("{test}: skipped (no rex server answers)");
    false
}

struct Setup<'a> {
    slots: u8,
    pane: Pane,
    plan: &'a str,
    /// Replaces the default proof (`cargo test`).
    proof: Option<&'a str>,
    cap_wait: u64,
}

impl Default for Setup<'_> {
    fn default() -> Self {
        Setup {
            slots: 2,
            pane: Pane::Headless,
            plan: "",
            proof: None,
            cap_wait: 3600,
        }
    }
}

/// One conductor over one temp repo, with its crews' scripts.
struct Fw {
    sandbox: TestSandbox,
    root: PathBuf,
    conductor: Option<Child>,
    runs: usize,
    pane: Pane,
    /// The real rex and its server's endpoint, for a rex run.
    rex: Option<(PathBuf, String)>,
}

#[derive(Debug, Clone)]
struct ResultRow {
    task: String,
    attempt: i64,
    harness: String,
    model: String,
    tokens_in: i64,
    tokens_out: i64,
    outcome: String,
}

#[derive(Debug, Clone)]
struct GateRow {
    task: String,
    head: i64,
    generation: i64,
    sha: String,
    pass: bool,
}

#[derive(Debug, Clone)]
struct PaneRow {
    task: String,
    role: String,
    session: String,
    harness: String,
    model: String,
    pane: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
struct Msg {
    from: String,
    to: String,
    body: String,
    state: String,
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

impl Fw {
    fn new(setup: &Setup) -> Fw {
        let sandbox = TestSandbox::new();
        let root = sandbox.root().join("work");
        let fw = Fw {
            root,
            sandbox,
            conductor: None,
            runs: 0,
            pane: setup.pane,
            rex: (setup.pane == Pane::Rex).then(|| rex_server().expect("a rex server")),
        };
        for dir in ["flags", "seen", "tmux"] {
            std::fs::create_dir_all(fw.root.join(dir)).unwrap();
        }
        // Every tmux call the conductor makes is logged, then run.
        let shim = fw.sandbox.bin_dir().join("tmux");
        write(
            &shim,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec /usr/bin/tmux \"$@\"\n",
                fw.root.join("tmux.log").display()
            ),
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        // So is every rex call.
        if let Some((rex, _)) = &fw.rex {
            let shim = fw.sandbox.bin_dir().join("rex");
            write(
                &shim,
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                    fw.root.join("rex.log").display(),
                    rex.display()
                ),
            );
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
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
        let pane = setup.pane.name();
        let proof = setup.proof.unwrap_or("cargo test");
        let ladder = (0..3)
            .map(|t| format!("\"stub:scripts/t{t}/{{task}}.json\""))
            .collect::<Vec<_>>()
            .join(", ");
        write(
            &fw.root.join("fw.toml"),
            &format!(
                "slots = {}\npane = \"{pane}\"\nverify = \"cargo test\"\nproof = '{proof}'\n\
                 gate_timeout = 300\ncap_wait = {}\n\
                 [[repo]]\nname = \"tiny\"\npath = \"repo\"\n\
                 [roles]\nbuild = [{ladder}]\nreview = [\"relay:reviewer-haiku\"]\n",
                setup.slots, setup.cap_wait
            ),
        );
        write(&fw.root.join("plan.weave"), setup.plan);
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
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .current_dir(&self.root);
        if let Some((_, endpoint)) = &self.rex {
            cmd.env("REX_SERVER", endpoint)
                .env("REX_AUTOSTART", "false");
        }
        cmd
    }

    /// The real rex, on the run's server.
    fn rex(&self, args: &[&str]) -> Output {
        let (bin, endpoint) = self.rex.as_ref().expect("a rex run");
        Command::new(bin)
            .env("REX_SERVER", endpoint)
            .env("REX_AUTOSTART", "false")
            .args(args)
            .output()
            .unwrap()
    }

    /// The conductor's rex session, one per state dir.
    fn rex_session(&self) -> String {
        let state = self.root.canonicalize().unwrap().join(".fw");
        fw_proc::pane::Rex::for_state_dir(&state).session
    }

    /// The labels of the rex session's blocks, in order.
    fn rex_labels(&self) -> Vec<String> {
        let out = self.rex(&["block", "ls", "-s", &self.rex_session(), "--json"]);
        let list: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        list["blocks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["label"].as_str().map(str::to_string))
            .collect()
    }

    /// With rex, a slot's next launch closed its previous finished block: no
    /// label is on two blocks.
    fn assert_one_block_per_slot(&self) {
        if self.pane != Pane::Rex {
            return;
        }
        let labels = self.rex_labels();
        let unique: BTreeSet<&String> = labels.iter().collect();
        assert_eq!(unique.len(), labels.len(), "{labels:?}");
    }

    /// Nothing was ever typed into a pane.
    fn assert_nothing_typed(&self) {
        let log = |name: &str| std::fs::read_to_string(self.root.join(name)).unwrap_or_default();
        let tmux = log("tmux.log");
        assert!(!tmux.contains("send-keys"), "{tmux}");
        let rex = log("rex.log");
        assert!(
            !rex.lines()
                .any(|l| l.split(' ').any(|w| w == "send" || w == "send-key")),
            "{rex}"
        );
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

    fn fw_env(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        self.cmd(FW)
            .envs(env.iter().copied())
            .arg("--config")
            .arg(self.root.join("fw.toml"))
            .args(args)
            .output()
            .unwrap()
    }

    fn fw(&self, args: &[&str]) -> Output {
        self.fw_env(&[], args)
    }

    fn ok(&self, args: &[&str]) {
        let out = self.fw(args);
        assert!(
            out.status.success(),
            "fw {args:?}: {out:?}\n{}",
            self.logs()
        );
    }

    /// `scripts/t<n>/<task>.json` for every tier: a resumed stub carries on
    /// in its own script whatever tier it runs on.
    fn script(&self, task: &str, script: &Value) {
        for t in 0..3 {
            write(
                &self.root.join(format!("scripts/t{t}/{task}.json")),
                &script.to_string(),
            );
        }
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

    /// A command that appends the turn's prompt to `seen/<name>`.
    fn log_prompt(&self, name: &str) -> String {
        format!(
            "printf '%s\\n' \"$FW_PROMPT\" >> {}",
            self.seen_path(name).display()
        )
    }

    /// A command that appends the slot's brief to `seen/<name>`.
    fn log_brief(&self, name: &str) -> String {
        format!("cat .fw/brief.md >> {}", self.seen_path(name).display())
    }

    /// A command that appends the resume notes to `seen/<name>`.
    fn log_resume(&self, name: &str) -> String {
        format!("cat .fw/resume.md >> {}", self.seen_path(name).display())
    }

    fn start(&mut self) {
        assert!(self.conductor.is_none());
        self.runs += 1;
        let log = std::fs::File::create(self.root.join(format!("fw-{}.log", self.runs))).unwrap();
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

    fn kill(&mut self) {
        let mut c = self.conductor.take().expect("a conductor runs");
        c.kill().unwrap();
        c.wait().unwrap();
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
        let mut out = String::new();
        for n in 1..=self.runs {
            let path = self.root.join(format!("fw-{n}.log"));
            out.push_str(&format!(
                "--- fw-{n}.log\n{}\n",
                std::fs::read_to_string(path).unwrap_or_default()
            ));
        }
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

    fn phase_is(&self, s: &Value, id: &str, want: &str) {
        assert_eq!(
            phase(s, id),
            want,
            "task `{id}`: {s:#}\nmessages: {:#?}\n{}",
            self.messages(),
            self.logs()
        );
    }

    fn finished(&self, secs: u64) -> Value {
        self.wait("every task finished", secs, |s| s["finished"] == true)
    }

    fn db(&self) -> Connection {
        let db = Connection::open(self.root.join(".fw/fw.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db
    }

    fn results(&self) -> Vec<ResultRow> {
        let db = self.db();
        let mut stmt = db
            .prepare(
                "SELECT task, attempt, harness, model, tokens_in, tokens_out, outcome \
                 FROM results ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok(ResultRow {
                task: r.get(0)?,
                attempt: r.get(1)?,
                harness: r.get(2)?,
                model: r.get(3)?,
                tokens_in: r.get(4)?,
                tokens_out: r.get(5)?,
                outcome: r.get(6)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn gates(&self) -> Vec<GateRow> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT task, head, generation, sha, pass FROM gates ORDER BY ts")
            .unwrap();
        stmt.query_map([], |r| {
            Ok(GateRow {
                task: r.get(0)?,
                head: r.get(1)?,
                generation: r.get(2)?,
                sha: r.get(3)?,
                pass: r.get(4)?,
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn panes(&self) -> Vec<PaneRow> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT task, role, session, harness, model, ref FROM panes")
            .unwrap();
        stmt.query_map([], |r| {
            let pane: Option<String> = r.get(5)?;
            Ok(PaneRow {
                task: r.get(0)?,
                role: r.get(1)?,
                session: r.get(2)?,
                harness: r.get(3)?,
                model: r.get(4)?,
                pane: pane.map(|p| serde_json::from_str(&p).unwrap()),
            })
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    fn pane(&self, task: &str, role: &str) -> Option<PaneRow> {
        self.panes()
            .into_iter()
            .find(|p| p.task == task && p.role == role)
    }

    fn messages(&self) -> Vec<Msg> {
        let Ok(db) = Connection::open(self.root.join(".fw/fw.db")) else {
            return Vec::new();
        };
        let Ok(mut stmt) =
            db.prepare(r#"SELECT "from", "to", body, state FROM messages ORDER BY id"#)
        else {
            return Vec::new();
        };
        stmt.query_map([], |r| {
            Ok(Msg {
                from: r.get(0)?,
                to: r.get(1)?,
                body: r.get(2)?,
                state: r.get(3)?,
            })
        })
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

    /// Every mailbox as a reader rebuilds it from the event log alone: each
    /// `Mail` note writes a message, each `MailState` note moves it.
    fn mail_from_log(&self) -> Vec<Msg> {
        let mut out: BTreeMap<u64, Msg> = BTreeMap::new();
        for e in self.events() {
            if let Some(m) = e.get("Mail") {
                let text = |k: &str| m[k].as_str().unwrap().to_string();
                let msg = Msg {
                    from: text("from"),
                    to: text("to"),
                    body: text("body"),
                    state: text("state"),
                };
                out.insert(m["id"].as_u64().unwrap(), msg);
            } else if let Some(m) = e.get("MailState") {
                let msg = out.get_mut(&m["id"].as_u64().unwrap()).unwrap();
                msg.state = m["state"].as_str().unwrap().to_string();
            }
        }
        out.into_values().collect()
    }

    fn notices(&self, to: &str) -> Vec<String> {
        self.messages()
            .into_iter()
            .filter(|m| m.to == to)
            .map(|m| m.body)
            .collect()
    }

    /// Check 5: every commit on main's first-parent line since `start` has a
    /// passing gate record for that exact sha.
    fn assert_main_gated(&self, start: &str) -> Vec<String> {
        let line = self.git(&[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{start}..main"),
        ]);
        let gates = self.gates();
        let mut tasks = Vec::new();
        for sha in line.lines() {
            let g = gates.iter().find(|g| g.sha == sha && g.pass);
            let g = g.unwrap_or_else(|| {
                panic!(
                    "commit {sha} on main has no passing gate record\n{}\ngates: {gates:#?}",
                    self.git(&["log", "--graph", "--oneline", "main"])
                )
            });
            tasks.push(g.task.clone());
        }
        tasks
    }

    /// Check 8: every attempt a task used has a result row naming the
    /// harness, model, tokens and outcome.
    fn assert_results(&self, status: &Value) {
        let rows = self.results();
        for r in &rows {
            assert!(
                !r.harness.is_empty() && !r.model.is_empty() && !r.outcome.is_empty(),
                "{r:?}"
            );
            assert!(r.tokens_in >= 0 && r.tokens_out >= 0, "{r:?}");
        }
        for t in status["tasks"].as_array().unwrap() {
            let id = t["id"].as_str().unwrap();
            let failed = t["attempts"].as_i64().unwrap();
            let used = match t["phase"].as_str().unwrap() {
                "Done" => failed + 1,
                _ if self.pane(id, "build").is_none() => 0,
                _ => failed,
            };
            let have: BTreeSet<i64> = rows
                .iter()
                .filter(|r| r.task == id)
                .map(|r| r.attempt)
                .collect();
            assert_eq!(
                have,
                (1..=used).collect::<BTreeSet<_>>(),
                "result rows of `{id}` ({t}): {rows:#?}"
            );
        }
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
        match self.pane {
            Pane::Tmux => drop(self.cmd("tmux").arg("kill-server").output()),
            Pane::Rex => drop(self.rex(&["kill", &self.rex_session()])),
            Pane::Headless => {}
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

/// Live stub crews of this sandbox: (task, pid). A zombie is not live.
fn crews(root: &Path) -> Vec<(String, i32)> {
    let root = root.display().to_string();
    procs()
        .into_iter()
        .filter(|(pid, args)| {
            args.get(1).is_some_and(|a| a == "stub-harness")
                && args.iter().any(|a| a.contains(&root))
                && std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                    s.rsplit(')')
                        .next()
                        .and_then(|r| r.split_whitespace().next())
                        != Some("Z")
                })
        })
        .filter_map(|(pid, args)| {
            let script = args.iter().skip_while(|a| *a != "--script").nth(1)?;
            let task = Path::new(script)
                .file_stem()?
                .to_string_lossy()
                .into_owned();
            Some((task, pid))
        })
        .collect()
}

fn alive(pid: i64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit(')')
            .next()
            .and_then(|r| r.split_whitespace().next())
            != Some("Z")
    })
}

fn ppid(pid: i64) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(')')
        .next()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Samples the crews every 100 ms while a test runs: every pid each task
/// ever had, and the most crews alive at once, per task and in all.
struct Sampler {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Sample>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default, Debug, Clone)]
struct Sample {
    pids: BTreeMap<String, BTreeSet<i32>>,
    most_per_task: usize,
    most: usize,
    /// Running crews checked against their pane, and the violations of
    /// "a running crew's pane is alive and runs it".
    pane_checks: usize,
    pane_faults: Vec<String>,
}

impl Sampler {
    fn start(fw: &Fw) -> Sampler {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Sample::default()));
        let root = fw.root.clone();
        let probe: Option<Probe> = match fw.pane {
            Pane::Tmux => {
                let mut cmd = fw.cmd("tmux");
                cmd.args([
                    "list-panes",
                    "-a",
                    "-F",
                    "#{pane_id} #{pane_dead} #{pane_pid}",
                ]);
                Some(Box::new(move |pane: &Value| {
                    let list = String::from_utf8(cmd.output().ok()?.stdout).ok()?;
                    let id = pane["pane"].as_str()?;
                    let line = list.lines().find(|l| l.split(' ').next() == Some(id))?;
                    let f: Vec<&str> = line.split(' ').collect();
                    Some((f[1] != "0", f[2].parse().unwrap_or(0)))
                }))
            }
            Pane::Rex => {
                let (bin, endpoint) = fw.rex.clone().unwrap();
                Some(Box::new(move |pane: &Value| {
                    let out = Command::new(&bin)
                        .env("REX_SERVER", &endpoint)
                        .env("REX_AUTOSTART", "false")
                        .args(["block", "call", "-s", pane["session"].as_str()?])
                        .args(["-b", pane["block"].as_str()?, "process"])
                        .output()
                        .ok()?;
                    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
                    Some((!v["last_exit"].is_null(), v["child"]["pid"].as_i64()?))
                }))
            }
            Pane::Headless => None,
        };
        let db = root.join(".fw/fw.db");
        let thread = {
            let (stop, seen) = (stop.clone(), seen.clone());
            std::thread::spawn(move || {
                let mut probe = probe;
                while !stop.load(Ordering::SeqCst) {
                    let now = crews(&root);
                    let mut per: BTreeMap<String, usize> = BTreeMap::new();
                    {
                        let mut s = seen.lock().unwrap();
                        for (task, pid) in &now {
                            *per.entry(task.clone()).or_default() += 1;
                            s.pids.entry(task.clone()).or_default().insert(*pid);
                        }
                        s.most = s.most.max(now.len());
                        s.most_per_task = s
                            .most_per_task
                            .max(per.values().copied().max().unwrap_or(0));
                    }
                    if let Some(cmd) = probe.as_mut() {
                        let (checked, faults) = pane_faults(cmd, &db);
                        let mut s = seen.lock().unwrap();
                        s.pane_checks += checked;
                        s.pane_faults.extend(faults);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        Sampler {
            stop,
            seen,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> Sample {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
        self.seen.lock().unwrap().clone()
    }
}

/// A pane's state, read from its multiplexer: (exited, the pid it runs);
/// `None` when there is no such pane.
type Probe = Box<dyn FnMut(&Value) -> Option<(bool, i64)> + Send>;

/// For each build crew whose process runs (pid alive): its pane is alive and
/// is the parent of `fw exec`'s harness.
fn pane_faults(probe: &mut Probe, db: &Path) -> (usize, Vec<String>) {
    let Ok(conn) = Connection::open(db) else {
        return (0, Vec::new());
    };
    let rows: Vec<(String, Option<i64>, Option<String>)> = conn
        .prepare("SELECT task, pid, ref FROM panes WHERE role = 'build' AND exited = 0")
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map(|rows| rows.flatten().collect())
        })
        .unwrap_or_default();
    let (mut checked, mut faults) = (0, Vec::new());
    for (task, pid, pane) in rows {
        let (Some(pid), Some(pane)) = (pid, pane) else {
            continue;
        };
        if !alive(pid) {
            continue;
        }
        checked += 1;
        let pane: Value = serde_json::from_str(&pane).unwrap();
        match probe(&pane) {
            Some((false, pane_pid)) => {
                // The pane runs `fw exec`; the harness is its child. A
                // harness that just exited may already be reparented.
                if alive(pid) && ppid(pid) != Some(pane_pid) && alive(pane_pid) {
                    faults.push(format!("{task}: harness {pid} is not run by pane {pane}"));
                }
            }
            other => {
                if alive(pid) {
                    faults.push(format!(
                        "{task}: pane {pane} not alive ({other:?}) while {pid} runs"
                    ));
                }
            }
        }
    }
    (checked, faults)
}

fn write_test(file: &str, want: u32, msg: &str, comment: &str) -> String {
    format!(
        "mkdir -p tests && printf '%s\\n' '{comment}' '#[test]' 'fn {file}() {{ assert_eq!(tiny::one(), {want}, \"{msg}\"); }}' > tests/{file}.rs"
    )
}

fn passing(file: &str) -> String {
    write_test(file, 1, file, "//")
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

fn phase(status: &Value, id: &str) -> String {
    task(status, id)["phase"].as_str().unwrap().to_string()
}

/// Checks 1, 5 and 8: three tasks from a Weave plan run unattended on 2
/// slots; two merge (one in two commits), one blocks with a reason; main's
/// every commit was gated at that sha; every attempt has its result row.
#[test]
fn three_tasks_run_unattended_on_two_slots() {
    let mut fw = Fw::new(&Setup {
        plan: "plan one\nstage 1\n  task a touches tests/a.rs review never\n  \
               task b touches tests/b.rs tests/b2.rs review never\n  \
               task c touches tests/c.rs review never budget 1\n",
        ..Setup::default()
    });
    fw.script(
        "a",
        &json!({"turns": [turn(&[passing("a"), commit("a")], done("a"))]}),
    );
    fw.script(
        "b",
        &json!({"turns": [turn(
            &[passing("b"), commit("b one"), passing("b2"), commit("b two")],
            done("b"),
        )]}),
    );
    fw.script(
        "c",
        &json!({"turns": [turn(&[write_test("c", 2, "c is wrong", "//"), commit("c")], done("c"))]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    let sampler = Sampler::start(&fw);
    fw.plan();
    let s = fw.finished(120);
    let sample = sampler.finish();
    fw.phase_is(&s, "a", "Done");
    fw.phase_is(&s, "b", "Done");
    fw.phase_is(&s, "c", "Blocked");
    assert!(
        fw.notices("captain")
            .iter()
            .any(|n| n == "Task `c` blocked: its attempts ran out."),
        "{:#?}",
        fw.messages()
    );
    assert!(sample.most <= 2, "more crews than slots: {sample:?}");
    let landed = fw.assert_main_gated(&start);
    assert_eq!(
        landed.iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([&"a".to_string(), &"b".to_string()])
    );
    assert_eq!(fw.git(&["show", "main:tests/b2.rs"]).lines().count(), 3);
    fw.assert_results(&s);
    let rows = fw.results();
    assert!(
        rows.iter().any(|r| r.task == "c" && r.outcome == "red"),
        "{rows:#?}"
    );
    assert!(
        rows.iter()
            .all(|r| r.harness == "stub" && r.tokens_in == 11),
        "{rows:#?}"
    );
    fw.stop();
}

/// Check 2: both crews run in tmux panes the whole time; a paused crew is
/// never interrupted or ended, though a `--now` message and its own `fw
/// done` would do both, until `fw resume`.
#[test]
fn crews_live_in_tmux_panes_and_pause_leaves_one_alone() {
    crews_live_in_panes(Pane::Tmux);
}

/// Check 2 in rex blocks.
#[test]
fn crews_live_in_rex_panes_and_pause_leaves_one_alone() {
    if rex_or_skip("crews_live_in_rex_panes_and_pause_leaves_one_alone") {
        crews_live_in_panes(Pane::Rex);
    }
}

fn crews_live_in_panes(pane: Pane) {
    let mut fw = Fw::new(&Setup {
        pane,
        plan: "plan panes\nstage 1\n  task a touches tests/a.rs review never\n  \
               task b touches tests/b.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "a",
        &json!({"linger": true, "turns": [
            turn(&[fw.wait_flag("a-go"), passing("a"), commit("a")], done("a")),
            turn(&[fw.log_prompt("a")], done("a")),
        ]}),
    );
    fw.script(
        "b",
        &json!({"turns": [turn(&["sleep 1".into(), passing("b"), commit("b")], done("b"))]}),
    );
    fw.start();
    let sampler = Sampler::start(&fw);
    fw.plan();
    let s = fw.wait("a's crew", 60, |s| task(s, "a")["pid"].is_u64());
    let pid = task(&s, "a")["pid"].as_i64().unwrap();
    fw.ok(&["pause", "a"]);
    assert_eq!(fw.status().unwrap()["tasks"][0]["paused"], true);

    // A `--now` message would interrupt the turn; paused, it waits.
    fw.ok(&["send", "a", "--now", "steer from you"]);
    std::thread::sleep(Duration::from_millis(1500));
    let s = fw.status().unwrap();
    assert!(alive(pid), "a paused crew was interrupted");
    assert_eq!(task(&s, "a")["launches"], 1);
    assert_eq!(task(&s, "a")["pid"].as_i64(), Some(pid));
    assert!(
        fw.messages()
            .iter()
            .any(|m| m.body == "steer from you" && m.state == "queued")
    );

    // Its turn ends (the message rides the turn end), it reports done: the
    // end of its process is due, and waits for resume.
    fw.touch("a-go");
    fw.wait("a's gate", 60, |s| phase(s, "a") != "Building");
    fw.until("the steer to reach a at its turn end", 10, || {
        fw.seen("a").contains("steer from you")
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(alive(pid), "a paused crew was ended");
    assert_eq!(task(&fw.status().unwrap(), "a")["paused"], true);
    fw.ok(&["resume", "a"]);
    fw.until("a's process to end on resume", 15, || !alive(pid));
    let s = fw.finished(120);
    let sample = sampler.finish();
    fw.phase_is(&s, "a", "Done");
    fw.phase_is(&s, "b", "Done");
    assert_eq!(task(&s, "a")["launches"], 1);
    assert!(
        sample.pane_checks > 0 && sample.pane_faults.is_empty(),
        "{sample:#?}"
    );
    assert_eq!(sample.pids.get("b").map(BTreeSet::len), Some(1));
    for p in fw.panes() {
        assert_eq!(p.pane.as_ref().unwrap()["backend"], pane.name(), "{p:?}");
    }
    fw.assert_nothing_typed();
    fw.assert_one_block_per_slot();
    fw.stop();
}

/// Check 3: the conductor is SIGKILLed while both crews are mid-turn and
/// restarted; it adopts the live panes, no task ever has a second process,
/// and every task finishes.
#[test]
fn a_killed_conductor_adopts_live_panes() {
    adopts_live_panes(Pane::Tmux);
}

/// Check 3 in rex blocks.
#[test]
fn a_killed_conductor_adopts_live_rex_panes() {
    if rex_or_skip("a_killed_conductor_adopts_live_rex_panes") {
        adopts_live_panes(Pane::Rex);
    }
}

fn adopts_live_panes(pane: Pane) {
    let mut fw = Fw::new(&Setup {
        pane,
        plan: "plan restart\nstage 1\n  task a touches tests/a.rs review never\n  \
               task b touches tests/b.rs review never\n  task c touches tests/c.rs review never\n",
        ..Setup::default()
    });
    for t in ["a", "b", "c"] {
        let go = fw.wait_flag(&format!("{t}-go"));
        fw.script(
            t,
            &json!({"turns": [turn(&[go, passing(t), commit(t)], done(t))]}),
        );
    }
    fw.start();
    let sampler = Sampler::start(&fw);
    fw.plan();
    // The pid comes from the crew's own report and the pane from the
    // process lane: either can land first.
    let s = fw.wait("a and b mid-turn in their panes", 60, |s| {
        ["a", "b"].iter().all(|t| {
            task(s, t)["pid"].is_u64() && fw.pane(t, "build").is_some_and(|p| p.pane.is_some())
        })
    });
    let pids: Vec<i64> = ["a", "b"]
        .map(|t| task(&s, t)["pid"].as_i64().unwrap())
        .to_vec();
    let panes: Vec<Value> = ["a", "b"]
        .map(|t| fw.pane(t, "build").unwrap().pane.unwrap())
        .to_vec();
    fw.kill();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        pids.iter().all(|p| alive(*p)),
        "crews died with the conductor"
    );
    fw.start();
    let s = fw.wait("the adopted crews", 30, |s| {
        s["tasks"].as_array().unwrap().len() == 3
    });
    for (i, t) in ["a", "b"].iter().enumerate() {
        assert_eq!(task(&s, t)["pid"].as_i64(), Some(pids[i]), "{s}");
        assert_eq!(task(&s, t)["launches"], 1, "{s}");
        assert_eq!(fw.pane(t, "build").unwrap().pane.unwrap(), panes[i]);
    }
    fw.touch("a-go");
    fw.touch("b-go");
    fw.wait("c's crew", 60, |s| task(s, "c")["pid"].is_u64());
    fw.touch("c-go");
    let s = fw.finished(120);
    let sample = sampler.finish();
    for t in ["a", "b", "c"] {
        fw.phase_is(&s, t, "Done");
        assert_eq!(task(&s, t)["launches"], 1, "a second launch of {t}");
        assert_eq!(sample.pids.get(t).map(BTreeSet::len), Some(1), "{sample:?}");
    }
    assert_eq!(sample.most_per_task, 1, "{sample:?}");
    assert!(sample.most <= 2, "{sample:?}");
    assert!(
        sample.pane_checks > 0 && sample.pane_faults.is_empty(),
        "{sample:#?}"
    );
    let restart = fw
        .events()
        .into_iter()
        .find_map(|e| e.get("Restart").cloned())
        .expect("a Restart event");
    assert_eq!(restart["running"], json!([0, 1]), "{restart}");
    fw.assert_nothing_typed();
    fw.assert_one_block_per_slot();
    fw.stop();
}

/// `fw up` with rex opens the lead, watch and slot blocks once, and `fw
/// doctor` checks the server.
#[test]
fn fw_up_opens_the_rex_session_once() {
    if !rex_or_skip("fw_up_opens_the_rex_session_once") {
        return;
    }
    let fw = Fw::new(&Setup {
        pane: Pane::Rex,
        plan: "plan up\nstage 1\n  task a touches tests/a.rs review never\n",
        ..Setup::default()
    });
    let up = fw.fw(&["up"]);
    assert!(up.status.success(), "{up:?}");
    let text = String::from_utf8_lossy(&up.stdout);
    assert!(text.contains(&fw.rex_session()), "{text}");
    let want = ["lead", "watch", "slot-0", "slot-1", "slot-2"];
    assert_eq!(fw.rex_labels(), want);
    fw.ok(&["up"]);
    assert_eq!(fw.rex_labels(), want, "a second `fw up` opened blocks");
    let doctor = fw.fw(&["doctor"]);
    let text = String::from_utf8_lossy(&doctor.stdout);
    for line in [
        "ok   rex on PATH",
        "ok   rex server answers",
        "ok   rex API revision 64",
    ] {
        assert!(text.contains(line), "{text}");
    }

    // A crew takes its slot's placeholder block's place and stays readable
    // once it has finished.
    fw.script(
        "a",
        &json!({"turns": [turn(&[passing("a"), commit("a")], done("a"))]}),
    );
    fw.plan();
    fw.phase_is(&fw.finished(120), "a", "Done");
    let mut labels = fw.rex_labels();
    labels.sort();
    assert_eq!(labels, ["lead", "slot-0", "slot-1", "slot-2", "watch"]);
    let crew = fw.pane("a", "build").unwrap().pane.unwrap();
    let block = crew["block"].as_str().unwrap();
    let process = fw.rex(&[
        "block",
        "call",
        "-s",
        &fw.rex_session(),
        "-b",
        block,
        "process",
    ]);
    let process: Value = serde_json::from_slice(&process.stdout).unwrap();
    assert!(process["last_exit"].is_object(), "{process}");
    fw.assert_nothing_typed();
    fw.ok(&["stop"]);
}

/// Check 4 (and 8): a planted failing verify turns the gate red; the same
/// session resumes, one model tier up, with the failing output in its
/// prompt; the third red blocks the task with a captain notice.
#[test]
fn a_red_gate_resumes_the_session_then_blocks() {
    let mut fw = Fw::new(&Setup {
        plan: "plan red\nstage 1\n  task r touches tests/r.rs review never\n",
        ..Setup::default()
    });
    let red = |n: u32| write_test("r", 2, &format!("planted failure {n}"), "//");
    fw.script(
        "r",
        &json!({"turns": [
            turn(&[red(1), commit("r1")], done("r")),
            turn(&[fw.log_resume("r2"), red(2), commit("r2")], done("r")),
            turn(&[fw.log_resume("r3"), red(3), commit("r3")], done("r")),
        ]}),
    );
    fw.start();
    fw.plan();
    let s = fw.finished(120);
    let r = task(&s, "r");
    assert_eq!(r["phase"], "Blocked");
    assert_eq!(
        (r["attempts"].as_i64(), r["tier"].as_i64()),
        (Some(3), Some(2))
    );
    assert_eq!(r["launches"], 3);
    let seen2 = fw.seen("r2");
    assert!(seen2.starts_with("Your last gate was red"), "{seen2}");
    assert!(seen2.contains("planted failure 1"), "{seen2}");
    let log = fw.root.join(".fw/logs/r/1-gate.log");
    assert!(
        seen2.contains(&format!("Full output: {}", log.display())),
        "{seen2}"
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("$ cargo test").count(), 2, "both runs: {text}");
    assert!(text.contains("planted failure 1"));
    assert!(
        fw.seen("r3").contains("planted failure 2"),
        "{}",
        fw.seen("r3")
    );
    // One session the whole way: resumed, never restarted.
    let p = fw.pane("r", "build").unwrap();
    assert_eq!(r["session"].as_str(), Some(p.session.as_str()));
    let rows = fw.results();
    let models: Vec<(i64, &str, &str)> = rows
        .iter()
        .map(|r| (r.attempt, r.outcome.as_str(), r.model.as_str()))
        .collect();
    assert_eq!(
        models,
        [
            (1, "red", "scripts/t0/{task}.json"),
            (2, "red", "scripts/t1/{task}.json"),
            (3, "red", "scripts/t2/{task}.json"),
        ]
    );
    let gated = fw
        .events()
        .into_iter()
        .filter(|e| e["GateResult"]["pass"] == false)
        .count();
    assert_eq!(gated, 3);
    assert!(
        fw.notices("captain")
            .iter()
            .any(|n| n == "Task `r` blocked: its attempts ran out."),
        "{:#?}",
        fw.messages()
    );
    fw.assert_results(&s);
    fw.stop();
}

/// Check 6: A asks the contract's owner B with `fw need decision` while B
/// is mid-turn; the question reaches B only at its turn end, in the hook's
/// block reason; B's answer resumes A; a captain `--now` stops B and resumes
/// the same session with the message first, at no attempt's cost. Nothing is
/// typed into any pane.
#[test]
fn a_need_waits_for_the_owner_turn_end_and_now_steers() {
    let mut fw = Fw::new(&Setup {
        pane: Pane::Tmux,
        plan: "plan ask\nstage 1\n  task b gives api touches tests/b_api.rs tests/b.rs review never\n  \
               task a needs api touches tests/a.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "b",
        &json!({"turns": [
            turn(&[passing("b_api"), commit("api"), "fw freeze api".into(), fw.wait_flag("b-go")], json!("end")),
            turn(&[fw.log_prompt("b"), "fw send a 'use u32 ids'".into(), fw.wait_flag("b-never")], json!("end")),
            turn(&[fw.log_resume("b-resume"), passing("b"), commit("b")], done("b")),
        ]}),
    );
    fw.script(
        "a",
        &json!({"turns": [
            turn(&[passing("a"), commit("a")], json!({"need": {"kind": "decision", "contract": "api", "text": "which id type?"}})),
            turn(&[fw.log_resume("a")], done("a")),
        ]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    fw.plan();
    let s = fw.wait("the need routed to b", 60, |s| {
        s["needs"]
            .as_array()
            .is_some_and(|n| n.len() == 1 && n[0]["to"] == "b")
    });
    let b_pid = task(&s, "b")["pid"].as_i64().unwrap();
    std::thread::sleep(Duration::from_millis(1000));
    let q = fw
        .messages()
        .into_iter()
        .find(|m| m.from == "a" && m.to == "b")
        .expect("the question in b's inbox");
    assert_eq!(q.state, "queued", "delivered before b's turn end");
    assert!(q.body.contains("which id type?"));
    assert!(alive(b_pid) && fw.seen("b").is_empty(), "b was interrupted");
    assert_eq!(task(&fw.status().unwrap(), "b")["launches"], 1);

    fw.touch("b-go");
    fw.until("the question in b's turn-end reason", 30, || {
        fw.seen("b").contains("which id type?")
    });
    fw.until("b's answer to resume a", 30, || {
        fw.seen("a").contains("use u32 ids")
    });
    assert!(fw.seen("a").contains("Message from b:"), "{}", fw.seen("a"));

    // B waits in its second turn; the captain steers it now.
    let session = task(&fw.status().unwrap(), "b")["session"].clone();
    let out = fw.fw_env(
        &[("FW_SESSION", "captain")],
        &["send", "b", "--now", "captain: log it"],
    );
    assert!(out.status.success(), "{out:?}");
    fw.until("b to resume with the captain's message", 30, || {
        fw.seen("b-resume").contains("captain: log it")
    });
    assert!(
        fw.seen("b-resume")
            .starts_with("Message from captain:\ncaptain: log it"),
        "{}",
        fw.seen("b-resume")
    );
    let s = fw.finished(120);
    let b = task(&s, "b");
    assert_eq!(
        (b["launches"].as_i64(), b["attempts"].as_i64()),
        (Some(2), Some(0))
    );
    assert_eq!(b["session"], session);
    fw.phase_is(&s, "a", "Done");
    fw.phase_is(&s, "b", "Done");
    assert_eq!(fw.assert_main_gated(&start), ["b", "a"]);
    fw.assert_results(&s);
    let tmux = std::fs::read_to_string(fw.root.join("tmux.log")).unwrap();
    assert!(
        tmux.contains("new-session") && !tmux.contains("send-keys"),
        "{tmux}"
    );
    fw.stop();
}

/// Two crews parked on `fw need` keep their worktrees while their processes
/// end: on 2 slots with the default spare worktree a third task starts in
/// the spare, a fourth waits for a worktree, the answered askers resume in
/// their own worktrees (their stub turn sees the resume prompt) and every
/// task merges. Never more crews than slots.
#[test]
fn parked_crews_keep_their_worktrees_and_the_run_finishes() {
    let mut fw = Fw::new(&Setup {
        plan: "plan park\nstage 1\n  task a touches tests/a.rs review never\n  \
               task b touches tests/b.rs review never\n  \
               task c touches tests/c.rs review never\n  \
               task d touches tests/d.rs review never\n",
        ..Setup::default()
    });
    for t in ["a", "b"] {
        fw.script(
            t,
            &json!({"turns": [
                turn(&[passing(t), commit(t)], json!({"need": {"kind": "help", "text": format!("{t} asks")}})),
                turn(&[fw.log_prompt(t), fw.log_resume(&format!("{t}-resume"))], done(t)),
            ]}),
        );
    }
    fw.script(
        "c",
        &json!({"turns": [turn(&[fw.wait_flag("c-go"), passing("c"), commit("c")], done("c"))]}),
    );
    fw.script(
        "d",
        &json!({"turns": [turn(&[passing("d"), commit("d")], done("d"))]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    let sampler = Sampler::start(&fw);
    fw.plan();
    let s = fw.wait("a and b parked, c in the spare worktree", 60, |s| {
        task(s, "a")["parked"] == true
            && task(s, "b")["parked"] == true
            && task(s, "c")["pid"].is_u64()
    });
    assert_eq!(task(&s, "c")["slot"], 2);
    fw.phase_is(&s, "d", "Ready");
    assert_eq!(s["needs"][0]["rung"], "captain");
    assert!(
        s["needs"][0]["moves_in_s"]
            .as_u64()
            .is_some_and(|m| m <= 600)
    );

    fw.ok(&["send", "a", "answer for a"]);
    fw.until("a to resume with its answer", 30, || {
        fw.seen("a-resume").contains("answer for a")
    });
    assert!(
        fw.seen("a").contains("Read .fw/resume.md and continue."),
        "{}",
        fw.seen("a")
    );
    fw.phase_is(&fw.status().unwrap(), "d", "Ready");
    fw.ok(&["send", "b", "answer for b"]);
    fw.touch("c-go");
    let s = fw.finished(180);
    let sample = sampler.finish();
    for t in ["a", "b", "c", "d"] {
        fw.phase_is(&s, t, "Done");
    }
    assert!(sample.most <= 2, "more crews than slots: {sample:?}");
    assert_eq!(fw.assert_main_gated(&start).len(), 4);
    assert!(fw.seen("b-resume").contains("answer for b"));
    fw.assert_results(&s);
    fw.stop();
}

/// `fw amend` from the captain widens a running task's claim: a claim over
/// an active task's paths is refused and a crew may not amend; the note
/// reaches the crew at its turn end, and the next gate takes the file the
/// plan left out, so the task merges instead of turning red.
#[test]
fn the_captain_amends_a_running_task() {
    let mut fw = Fw::new(&Setup {
        plan: "plan amend\nstage 1\n  task a touches tests/a.rs review never budget 1\n  \
               task b touches tests/b.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "a",
        &json!({"turns": [
            turn(&[passing("a"), passing("a2"), commit("a"), fw.wait_flag("a-go")], done("a")),
            turn(&[fw.log_prompt("a"), fw.log_brief("a-brief")], done("a")),
        ]}),
    );
    fw.script(
        "b",
        &json!({"turns": [turn(&[fw.wait_flag("b-go"), passing("b"), commit("b")], done("b"))]}),
    );
    fw.start();
    fw.plan();
    let s = fw.wait("both crews running", 60, |s| {
        task(s, "a")["pid"].is_u64() && task(s, "b")["pid"].is_u64()
    });
    let captain = [("FW_SESSION", "captain")];
    let out = fw.fw_env(
        &captain,
        &["amend", "a", "--touches", "tests/a.rs", "tests/b.rs"],
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("active task `b` holds"),
        "{out:?}"
    );
    let crew = task(&s, "b")["session"].as_str().unwrap().to_string();
    let out = fw.fw_env(&[("FW_SESSION", &crew)], &["amend", "a", "--budget", "2"]);
    assert!(!out.status.success(), "{out:?}");
    let out = fw.fw_env(
        &captain,
        &[
            "amend",
            "a",
            "--touches",
            "tests/a.rs",
            "tests/a2.rs",
            "--budget",
            "2",
            "--verify",
            "cargo test --test a",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    fw.touch("a-go");
    fw.until("the amendment at a's turn end", 30, || {
        fw.seen("a").contains("The captain amended your task")
    });
    assert!(
        fw.seen("a").contains("- touches: tests/a.rs, tests/a2.rs"),
        "{}",
        fw.seen("a")
    );
    // The brief in its slot says the amended verify, never the old one.
    let brief = fw.seen("a-brief");
    assert!(
        brief.contains("```sh\ncargo test --test a\n```")
            && !brief.contains("```sh\ncargo test\n```"),
        "{brief}"
    );
    fw.wait("a on main", 120, |s| phase(s, "a") == "Done");
    fw.touch("b-go");
    let s = fw.finished(120);
    fw.phase_is(&s, "b", "Done");
    assert_eq!(task(&s, "a")["attempts"], 0);
    assert!(!fw.git(&["show", "main:tests/a2.rs"]).is_empty());
    fw.assert_results(&s);
    fw.stop();
}

/// Check 7: a contract's two consumers launch once the owner freezes it,
/// before the owner finishes; all three merge, the owner first.
#[test]
fn consumers_start_on_freeze_and_merge_after_the_owner() {
    let mut fw = Fw::new(&Setup {
        slots: 3,
        plan: "plan contract\nstage 1\n  task o gives api touches tests/o_api.rs tests/o.rs review never\n  \
               task c1 needs api touches tests/c1.rs review never\n  \
               task c2 needs api touches tests/c2.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "o",
        &json!({"turns": [turn(
            &[
                passing("o_api"),
                commit("api"),
                fw.wait_flag("o-freeze"),
                "fw freeze api".into(),
                fw.wait_flag("o-go"),
                passing("o"),
                commit("o"),
            ],
            done("o"),
        )]}),
    );
    for c in ["c1", "c2"] {
        fw.script(
            c,
            &json!({"turns": [turn(&[passing(c), commit(c)], done(c))]}),
        );
    }
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    fw.plan();
    fw.wait("o's crew", 60, |s| task(s, "o")["pid"].is_u64());
    std::thread::sleep(Duration::from_millis(500));
    let s = fw.status().unwrap();
    for c in ["c1", "c2"] {
        fw.phase_is(&s, c, "Ready");
    }
    fw.touch("o-freeze");
    fw.wait("both consumers launched while o builds", 60, |s| {
        ["c1", "c2"].iter().all(|c| task(s, c)["launches"] == 1) && phase(s, "o") == "Building"
    });
    let frozen = fw.events().iter().position(|e| e.get("Frozen").is_some());
    assert!(frozen.is_some(), "no freeze recorded");
    fw.wait("consumers held for their owner", 60, |s| {
        ["c1", "c2"].iter().all(|c| phase(s, c) == "Held")
    });
    fw.touch("o-go");
    let s = fw.finished(120);
    for t in ["o", "c1", "c2"] {
        fw.phase_is(&s, t, "Done");
    }
    let landed = fw.assert_main_gated(&start);
    assert_eq!(landed.len(), 3, "{landed:?}");
    assert_eq!(
        landed[0], "o",
        "a consumer merged before its owner: {landed:?}"
    );
    fw.assert_results(&s);
    fw.stop();
}

/// Check 7, second half: a plan whose tasks wait on each other is refused
/// before anything starts.
#[test]
fn a_cyclic_plan_is_refused_before_anything_starts() {
    let mut fw = Fw::new(&Setup {
        plan: "plan cyclic\nstage 1\n  task x needs ya gives xa touches tests/x.rs\n  \
               task y needs xa gives ya touches tests/y.rs\n",
        ..Setup::default()
    });
    fw.start();
    let before = fw.events();
    let out = fw.fw(&["plan", "plan.weave"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("plan refused: tasks wait on each other: x, y"),
        "{err}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fw.events(), before, "the refusal changed the run");
    assert!(before.iter().all(|e| e.get("Tick").is_some()), "{before:?}");
    let s = fw.status().unwrap();
    assert_eq!(s["tasks"], json!([]));
    assert!(fw.panes().is_empty());
    assert_eq!(fw.git(&["branch", "--list", "fw/*"]).trim(), "fw/next");
    fw.stop();
}

/// Check 8's cap, and a cap's wait survives a restart: a capped crew costs
/// no attempt and relaunches only once its reset time came, though the
/// conductor was killed in between.
#[test]
fn a_capped_crew_waits_for_its_reset_across_a_restart() {
    let mut fw = Fw::new(&Setup {
        plan: "plan cap\nstage 1\n  task k touches tests/k.rs review never\n",
        cap_wait: 5,
        ..Setup::default()
    });
    fw.script(
        "k",
        &json!({"turns": [
            turn(&[], json!("cap")),
            turn(&[passing("k"), commit("k")], done("k")),
        ]}),
    );
    fw.start();
    fw.plan();
    fw.until("k's cap", 30, || {
        fw.results().iter().any(|r| r.outcome == "capped")
    });
    let reset_at = fw
        .events()
        .into_iter()
        .find_map(|e| e["Capped"]["reset_at"].as_u64())
        .expect("a Capped event");
    fw.kill();
    fw.start();
    // Before the reset the crew stays down.
    while now_ms() + 300 < reset_at {
        let s = fw.status().unwrap();
        assert_eq!(
            task(&s, "k")["launches"],
            1,
            "relaunched before its cap reset"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let s = fw.finished(60);
    let k = task(&s, "k");
    assert_eq!(k["phase"], "Done");
    assert_eq!(
        (k["launches"].as_i64(), k["attempts"].as_i64()),
        (Some(2), Some(0))
    );
    let db = fw.db();
    let started: i64 = db
        .query_row(
            "SELECT started FROM panes WHERE task = 'k' AND role = 'build'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        started as u64 >= reset_at,
        "relaunched at {started}, cap reset at {reset_at}"
    );
    let rows = fw.results();
    let outcomes: Vec<(i64, &str)> = rows
        .iter()
        .map(|r| (r.attempt, r.outcome.as_str()))
        .collect();
    assert_eq!(outcomes, [(1, "capped"), (1, "green")], "{rows:#?}");
    assert!(
        fw.notices("captain")
            .iter()
            .any(|n| n.contains("hit a usage cap"))
    );
    fw.assert_results(&s);
    fw.stop();
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Drives the relay reviewer of every review session as it opens: reads its
/// prompt, then gives the verdict `verdict(round)` (rounds from 1).
fn reviewer(
    fw: &Fw,
    verdict: fn(usize) -> Value,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<Vec<String>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let root = fw.root.clone();
    let cmd = {
        let fw_cmd = fw.cmd(FW);
        let envs: Vec<(String, String)> = fw_cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        envs
    };
    let handle = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let run = |session: &str, args: &[&str]| -> Output {
                Command::new(FW)
                    .env_clear()
                    .envs(cmd.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .env("FW_SESSION", session)
                    .current_dir(&root)
                    .arg("--config")
                    .arg(root.join("fw.toml"))
                    .args(args)
                    .output()
                    .unwrap()
            };
            let mut handled = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                let open: Vec<String> = Connection::open(root.join(".fw/fw.db"))
                    .and_then(|db| {
                        db.prepare("SELECT session FROM panes WHERE role = 'review' AND exited = 0")
                            .and_then(|mut s| {
                                s.query_map([], |r| r.get(0)).map(|r| r.flatten().collect())
                            })
                    })
                    .unwrap_or_default();
                let fresh: Vec<String> =
                    open.into_iter().filter(|s| !handled.contains(s)).collect();
                for session in fresh {
                    let next = run(
                        &session,
                        &["relay", "next", "--session", &session, "--timeout", "30"],
                    );
                    assert!(next.status.success(), "relay next: {next:?}");
                    assert!(String::from_utf8_lossy(&next.stdout).contains(".fw/review.md"));
                    handled.push(session.clone());
                    let verdict = verdict(handled.len()).to_string();
                    let out = run(&session, &["done", "--json", &verdict]);
                    assert!(out.status.success(), "verdict: {out:?}");
                    let end = run(
                        &session,
                        &["relay", "end-turn", "--session", &session, "--timeout", "5"],
                    );
                    assert!(end.status.success(), "relay end-turn: {end:?}");
                    assert_eq!(String::from_utf8_lossy(&end.stdout), "[ended]\n");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            handled
        })
    };
    (stop, handle)
}

/// Cross-family review: a stub-built change is read by a relay reviewer;
/// "changes" sends the agenda to the author, whose new head is gated and
/// must be approved again; the first reviewer's late approval is refused;
/// main lands the approved head.
#[test]
fn a_cross_family_review_approves_the_exact_head() {
    let mut fw = Fw::new(&Setup {
        plan: "plan review\nstage 1\n  task v touches tests/v.rs tests/v2.rs review always\n",
        ..Setup::default()
    });
    fw.script(
        "v",
        &json!({"turns": [
            turn(&[passing("v"), commit("v")], done("v")),
            turn(&[fw.log_resume("v"), passing("v2"), commit("v2")], done("v")),
        ]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    let (stop, driver) = reviewer(&fw, |round| match round {
        1 => json!({"approve": false, "agenda": "add a second test"}),
        _ => json!({"approve": true}),
    });
    fw.plan();
    let s = fw.finished(120);
    stop.store(true, Ordering::SeqCst);
    let sessions = driver.join().unwrap();
    fw.phase_is(&s, "v", "Done");
    assert_eq!(sessions.len(), 2, "{sessions:?}");

    // Another family read it.
    let build = fw.pane("v", "build").unwrap();
    let review = fw.pane("v", "review").unwrap();
    assert_eq!(
        (build.harness.as_str(), review.harness.as_str()),
        ("stub", "relay")
    );
    assert_eq!(review.model, "reviewer-haiku");
    assert_eq!(review.session, sessions[1]);

    // A finished task's session reads ended to a relay driver, at once.
    let t0 = Instant::now();
    let next = fw.fw(&[
        "relay",
        "next",
        "--session",
        &build.session,
        "--timeout",
        "10",
    ]);
    assert_eq!(
        (
            next.status.code(),
            String::from_utf8_lossy(&next.stdout).as_ref()
        ),
        (Some(3), "[ended]\n"),
        "{next:?}"
    );
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());

    // The agenda reached the author, whose new head was gated and approved.
    assert!(
        fw.seen("v").contains("add a second test"),
        "{}",
        fw.seen("v")
    );
    let agenda = fw
        .messages()
        .into_iter()
        .find(|m| m.body == "add a second test")
        .unwrap();
    assert_eq!(
        (agenda.to.as_str(), agenda.state.as_str()),
        ("v", "delivered")
    );
    let verdicts: Vec<(i64, bool)> = fw
        .events()
        .into_iter()
        .filter_map(|e| {
            let r = e.get("ReviewResult")?;
            Some((r["head"].as_i64()?, r["approve"].as_bool()?))
        })
        .collect();
    assert_eq!(verdicts.len(), 2, "{verdicts:?}");
    assert!(
        !verdicts[0].1 && verdicts[1].1 && verdicts[0].0 != verdicts[1].0,
        "{verdicts:?}"
    );
    let passed: Vec<GateRow> = fw.gates().into_iter().filter(|g| g.pass).collect();
    assert_eq!(passed.len(), 2, "{passed:?}");
    assert_eq!(
        passed[1].head, verdicts[1].0,
        "approved head is not the gated head"
    );
    assert_eq!(fw.assert_main_gated(&start), ["v"]);
    assert_eq!(fw.git(&["rev-parse", "main"]), passed[1].sha);

    // A stale approval from the first reviewer is refused.
    let late = fw.fw_env(
        &[("FW_SESSION", &sessions[0])],
        &["done", "--json", r#"{"approve": true}"#],
    );
    assert!(!late.status.success(), "{late:?}");
    fw.assert_results(&s);
    fw.stop();
}

/// An unanswered need climbs a rung every ten minutes (clock moved by
/// `fw clock`): the owner, then the captain, then you; your answer resumes
/// the asker.
#[test]
fn an_unanswered_need_climbs_a_rung_every_ten_minutes() {
    let mut fw = Fw::new(&Setup {
        plan: "plan rung\nstage 1\n  task o gives api touches tests/o_api.rs tests/o.rs review never\n  \
               task q needs api touches tests/q.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "o",
        &json!({"turns": [
            turn(&[passing("o_api"), commit("api"), "fw freeze api".into(), fw.wait_flag("o-go")], json!("end")),
            turn(&[passing("o"), commit("o")], done("o")),
        ]}),
    );
    fw.script(
        "q",
        &json!({"turns": [
            turn(&[passing("q"), commit("q")], json!({"need": {"kind": "decision", "contract": "api", "text": "u32 or u64?"}})),
            turn(&[fw.log_resume("q")], done("q")),
        ]}),
    );
    fw.start();
    fw.plan();
    let to = |s: &Value| s["needs"][0]["to"].as_str().map(str::to_string);
    fw.wait("the need at its owner", 60, |s| {
        to(s).as_deref() == Some("o")
    });
    let asks = |who: &str| {
        fw.notices(who)
            .iter()
            .filter(|n| n.contains("Task `q` asks") && n.contains("u32 or u64?"))
            .count()
    };
    assert_eq!((asks("captain"), asks("you")), (0, 0));
    fw.ok(&["clock", "--advance", "599"]);
    assert_eq!(
        to(&fw.status().unwrap()).as_deref(),
        Some("o"),
        "climbed early"
    );
    fw.ok(&["clock", "--advance", "2"]);
    assert_eq!(to(&fw.status().unwrap()).as_deref(), Some("captain"));
    assert_eq!((asks("captain"), asks("you")), (1, 0));
    fw.ok(&["clock", "--advance", "601"]);
    assert_eq!(to(&fw.status().unwrap()).as_deref(), Some("you"));
    assert_eq!((asks("captain"), asks("you")), (1, 1));
    fw.ok(&["clock", "--advance", "3600"]);
    assert_eq!(
        to(&fw.status().unwrap()).as_deref(),
        Some("you"),
        "you never time out"
    );

    // The answer names the log sequence of the notice it answers; a second
    // answer to the same question is refused with the current one.
    let notice = fw
        .notices("you")
        .into_iter()
        .rfind(|n| n.contains("Task `q` asks"))
        .unwrap();
    let seen = notice.rsplit("--seen ").next().unwrap().trim().to_string();
    fw.ok(&["send", "q", "u64 please", "--seen", &seen]);
    let late = fw.fw(&["send", "q", "u32 after all", "--seen", &seen]);
    let err = String::from_utf8_lossy(&late.stderr);
    assert!(
        !late.status.success() && err.contains("task `q` changed at seq"),
        "{late:?}"
    );
    fw.until("your answer to resume q", 30, || {
        fw.seen("q").contains("u64 please")
    });
    fw.touch("o-go");
    let s = fw.finished(120);
    fw.phase_is(&s, "o", "Done");
    fw.phase_is(&s, "q", "Done");
    assert_eq!(s["needs"], json!([]));
    fw.assert_results(&s);
    fw.stop();
}

/// A message to a finished task bounces to its sender: to a running crew at
/// its turn end, to you in your inbox.
#[test]
fn a_message_to_a_finished_task_bounces_to_its_sender() {
    let mut fw = Fw::new(&Setup {
        plan: "plan bounce\nstage 1\n  task a touches tests/a.rs review never\n  \
               task b touches tests/b.rs review never\n",
        ..Setup::default()
    });
    fw.script(
        "a",
        &json!({"turns": [turn(&[passing("a"), commit("a")], done("a"))]}),
    );
    fw.script(
        "b",
        &json!({"turns": [
            turn(&[passing("b"), commit("b"), fw.wait_flag("b-go"), "fw send a 'late note'".into()], done("b")),
            turn(&[fw.log_prompt("b")], done("b")),
        ]}),
    );
    fw.start();
    fw.plan();
    fw.wait("a on main", 60, |s| phase(s, "a") == "Done");
    fw.touch("b-go");
    let s = fw.finished(120);
    fw.phase_is(&s, "b", "Done");
    let msgs = fw.messages();
    let late = msgs.iter().find(|m| m.body == "late note").unwrap();
    assert_eq!((late.from.as_str(), late.state.as_str()), ("b", "bounced"));
    let back = msgs
        .iter()
        .find(|m| m.to == "b" && m.body.starts_with("Not delivered: task `a` has finished"))
        .unwrap_or_else(|| panic!("{msgs:#?}"));
    assert_eq!(back.state, "delivered");
    assert!(
        fw.seen("b")
            .contains("Not delivered: task `a` has finished. Your message: late note")
    );

    fw.ok(&["send", "a", "from you"]);
    let msgs = fw.messages();
    assert!(
        msgs.iter()
            .any(|m| m.body == "from you" && m.state == "bounced")
    );
    assert!(
        fw.notices("you")
            .iter()
            .any(|n| n == "Not delivered: task `a` has finished. Your message: from you"),
        "{msgs:#?}"
    );
    fw.assert_results(&s);
    fw.stop();
    assert_eq!(
        fw.mail_from_log(),
        fw.messages(),
        "the log rebuilds every mailbox"
    );
}

/// A red batch proof rolls the culprit back out of `fw/next` and re-queues
/// the task merged after it; main never moves to the red batch; both land
/// once the culprit fixes its work.
#[test]
fn a_red_batch_rolls_back_the_culprit_and_requeues_the_rest() {
    let mut fw = Fw::new(&Setup {
        plan: "plan batch\nstage 1\n  task x touches tests/x.rs review never verify \"XVERIFY\"\n  \
               task y touches tests/y.rs review never\n",
        proof: Some("PROOF"),
        ..Setup::default()
    });
    // The proof holds until the test lets it go, and fails while any test
    // file carries the marker; so does x's own verify once the proof ran, so
    // the culprit search names x.
    let toml = std::fs::read_to_string(fw.root.join("fw.toml")).unwrap();
    let proof = format!(
        "{}; cargo test -q && ! grep -rq PROOF-FAIL tests",
        fw.wait_flag("proof")
    );
    write(&fw.root.join("fw.toml"), &toml.replace("PROOF", &proof));
    let plan = std::fs::read_to_string(fw.root.join("plan.weave")).unwrap();
    let verify = format!(
        "cargo test -q && ! {{ test -e {} && grep -rq PROOF-FAIL tests; }}",
        fw.flag("proof")
    );
    write(
        &fw.root.join("plan.weave"),
        &plan.replace("XVERIFY", &verify),
    );
    fw.script(
        "x",
        &json!({"turns": [
            turn(&[write_test("x", 1, "x", "// PROOF-FAIL"), commit("x")], done("x")),
            turn(&[passing("x"), commit("x fixed")], done("x")),
        ]}),
    );
    fw.script(
        "y",
        &json!({"turns": [turn(&[fw.wait_flag("y-go"), passing("y"), commit("y")], done("y"))]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    fw.plan();
    fw.wait("x merged into fw/next", 60, |s| phase(s, "x") == "Merged");
    fw.touch("y-go");
    fw.wait("y merged behind x while the proof runs", 60, |s| {
        s["merged"] == 2
    });
    fw.touch("proof");
    fw.until("the red batch", 60, || {
        fw.events()
            .iter()
            .any(|e| e["BatchResult"]["pass"] == false)
    });
    assert_eq!(
        fw.git(&["rev-parse", "main"]),
        start,
        "main moved to a red batch"
    );
    let s = fw.finished(120);
    fw.phase_is(&s, "x", "Done");
    fw.phase_is(&s, "y", "Done");
    assert_eq!(task(&s, "x")["attempts"], 1);
    assert_eq!(task(&s, "y")["attempts"], 0);
    let y_gates: BTreeSet<i64> = fw
        .gates()
        .into_iter()
        .filter(|g| g.task == "y" && g.pass)
        .map(|g| g.generation)
        .collect();
    assert_eq!(y_gates.len(), 2, "y was not re-gated after the rollback");
    let landed = fw.assert_main_gated(&start);
    assert_eq!(landed, ["y", "x"]);
    let x_rows: Vec<String> = fw
        .results()
        .into_iter()
        .filter(|r| r.task == "x")
        .map(|r| r.outcome)
        .collect();
    assert_eq!(x_rows, ["green", "proof red", "green"]);
    fw.assert_results(&s);
    fw.stop();
}

/// A red proof that every light verify passes (the proof's environment is
/// broken) charges no one: the captain hears of an infrastructure failure
/// with the proof's output, the task re-gates and re-merges, and no proof
/// runs again until `fw retry`, which lands it.
#[test]
fn a_red_proof_no_verify_explains_charges_no_one_until_retry() {
    let mut fw = Fw::new(&Setup {
        plan: "plan infra\nstage 1\n  task x touches tests/x.rs review never\n",
        proof: Some("PROOF"),
        ..Setup::default()
    });
    let toml = std::fs::read_to_string(fw.root.join("fw.toml")).unwrap();
    let broken = fw.flag("broken");
    let proof =
        format!("if [ -e {broken} ]; then echo proof env broken; exit 1; fi; cargo test -q");
    write(&fw.root.join("fw.toml"), &toml.replace("PROOF", &proof));
    fw.touch("broken");
    fw.script(
        "x",
        &json!({"turns": [turn(&[passing("x"), commit("x")], done("x"))]}),
    );
    let start = fw.git(&["rev-parse", "main"]);
    fw.start();
    fw.plan();
    fw.until("the infrastructure notice", 90, || {
        fw.notices("captain")
            .iter()
            .any(|n| n.starts_with("Infrastructure failure") && n.contains("proof env broken"))
    });
    fw.wait("x merged again", 60, |s| {
        phase(s, "x") == "Merged" && s["merged"] == 1
    });
    std::thread::sleep(Duration::from_millis(500));
    let proofs = |fw: &Fw| {
        fw.events()
            .iter()
            .filter(|e| e.get("BatchResult").is_some())
            .count()
    };
    assert_eq!(proofs(&fw), 1, "a proof ran while batching was held");
    let logs: Vec<String> = std::fs::read_dir(fw.root.join(".fw/logs/proof"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(
        logs.len() == 1 && logs[0].contains("proof env broken"),
        "{logs:?}"
    );
    assert_eq!(fw.git(&["rev-parse", "main"]), start);
    std::fs::remove_file(&broken).unwrap();
    fw.ok(&["retry"]);
    let s = fw.finished(60);
    fw.phase_is(&s, "x", "Done");
    assert_eq!(task(&s, "x")["attempts"], 0);
    assert_eq!(proofs(&fw), 2);
    let rows: Vec<String> = fw.results().into_iter().map(|r| r.outcome).collect();
    assert_eq!(rows, ["green"], "no one was charged");
    fw.stop();
}

/// `fw events` prints the log as JSON lines from a sequence on, the same
/// entries the store holds; `--follow` streams each new one as it lands.
#[test]
fn events_stream_the_log_as_json_lines() {
    use std::io::{BufRead, BufReader};
    let mut fw = Fw::new(&Setup {
        plan: "plan e\nstage 1\n  task e touches tests/e.rs review never\n",
        ..Setup::default()
    });
    fw.start();
    fw.ok(&["send", "captain", "first"]);
    let out = fw.fw(&["events", "--from", "1"]);
    assert!(out.status.success(), "{out:?}");
    let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let entries: Vec<Value> = lines.iter().map(|l| l["entry"].clone()).collect();
    assert_eq!(entries[..], fw.events()[..entries.len()]);
    let seqs: Vec<u64> = lines.iter().map(|l| l["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    let last = *seqs.last().unwrap();
    assert!(entries.iter().any(|e| e["Mail"]["body"] == "first"));
    let tail = fw.fw(&["events", "--from", &last.to_string()]);
    assert_eq!(String::from_utf8_lossy(&tail.stdout).lines().count(), 1);

    let mut follow = fw
        .cmd(FW)
        .arg("--config")
        .arg(fw.root.join("fw.toml"))
        .args(["events", "--follow", "--from", &(last + 1).to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let stdout = follow.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                return;
            }
        }
    });
    fw.ok(&["send", "captain", "second"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    while !seen
        .iter()
        .any(|l: &Value| l["entry"]["Mail"]["body"] == "second")
    {
        let wait = deadline.saturating_duration_since(Instant::now());
        let line = rx.recv_timeout(wait).expect("a followed entry");
        seen.push(serde_json::from_str(&line).unwrap());
    }
    assert!(seen.iter().all(|l| l["seq"].as_u64().unwrap() > last));
    follow.kill().unwrap();
    follow.wait().unwrap();
    fw.stop();
}
