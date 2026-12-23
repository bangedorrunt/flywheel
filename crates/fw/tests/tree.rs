//! Tree mode end to end on real processes: a temp cargo repo, `fw serve`
//! with `mode = "tree"` on headless panes (one test also in rex), and stub
//! crews that read the checkout of main and send programs with `fw try`.
//! The one tree composes, gates (fmt, clippy, tests), blames, reruns red
//! tests alone and lands; the conductor is SIGKILLed at the two points the
//! log cannot settle alone and must neither double-land nor lose a landing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use flywheel_test_sandbox::TestSandbox;
use serde_json::{Value, json};

const FW: &str = env!("CARGO_BIN_EXE_fw");

const LIB: &str = "pub fn one() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_is_one() {
        assert_eq!(super::one(), 1);
    }
}
";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Headless,
    Rex,
}

/// The running rex server: the binary on PATH and its endpoint.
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

/// With `REQUIRE_REX=1` a missing rex server fails; otherwise it skips.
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

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A program that writes a whole new file.
fn new_file(path: &str, text: &str) -> String {
    format!("@@ {path} new\n{text}")
}

/// A program of one edit.
fn edit(path: &str, old: &str, new: &str) -> String {
    format!("@@ {path}\n<<<<\n{old}\n====\n{new}\n>>>>\n")
}

/// An integration test file that passes.
fn passing(name: &str) -> String {
    format!("#[test]\nfn {name}() {{\n    assert_eq!(tiny::one(), 1);\n}}\n")
}

/// A test that holds the gate for three seconds, so the next programs
/// arrive while it runs and form one group.
fn slow() -> String {
    "#[test]\nfn slow() {\n    std::thread::sleep(std::time::Duration::from_secs(3));\n    assert_eq!(tiny::one(), 1);\n}\n".into()
}

fn turn(run: &[String], then: Value) -> Value {
    json!({"run": run, "then": then})
}

fn try_(program: &str) -> Value {
    json!({ "try": program })
}

struct Run {
    sandbox: TestSandbox,
    root: PathBuf,
    conductor: Option<Child>,
    runs: usize,
    rex: Option<(PathBuf, String)>,
}

#[derive(Debug, Clone)]
struct Row {
    task: String,
    attempt: i64,
    outcome: String,
    group: Option<i64>,
    reason: String,
}

impl Run {
    /// A tiny cargo repo and a tree-mode fw.toml; `plan` is the Weave plan.
    fn new(pane: Pane, slots: u8, plan: &str) -> Run {
        let sandbox = TestSandbox::new();
        let root = sandbox.root().join("work");
        let run = Run {
            sandbox,
            root,
            conductor: None,
            runs: 0,
            rex: (pane == Pane::Rex).then(|| rex_server().expect("a rex server")),
        };
        for dir in ["flags", "seen"] {
            std::fs::create_dir_all(run.root.join(dir)).unwrap();
        }
        let repo = run.root.join("repo");
        write(
            &repo.join("Cargo.toml"),
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&repo.join("src/lib.rs"), LIB);
        write(&repo.join(".gitignore"), "/target\n/Cargo.lock\n");
        run.git(&["init", "-q", "-b", "main"]);
        run.git(&["config", "user.name", "fw-test"]);
        run.git(&["config", "user.email", "fw-test@example.com"]);
        run.git(&["add", "."]);
        run.git(&["commit", "-qm", "init"]);
        let pane = if pane == Pane::Rex { "rex" } else { "headless" };
        write(
            &run.root.join("fw.toml"),
            &format!(
                "mode = \"tree\"\nslots = {slots}\npane = \"{pane}\"\nproof = \"cargo test\"\n\
                 lint = \"cargo clippy -q --all-targets -- -D warnings\"\ngate_timeout = 300\n\
                 [[repo]]\nname = \"tiny\"\npath = \"repo\"\n\
                 [roles]\nbuild = [\"stub:scripts/{{task}}.json\"]\n"
            ),
        );
        write(&run.root.join("plan.weave"), plan);
        run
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
        if let Some((bin, endpoint)) = &self.rex {
            let dir = bin.parent().unwrap().display().to_string();
            cmd.env("PATH", format!("{}:{dir}", self.sandbox.path_env()))
                .env("REX_SERVER", endpoint)
                .env("REX_AUTOSTART", "false");
        }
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

    fn script(&self, session: &str, turns: &[Value]) {
        write(
            &self.root.join(format!("scripts/{session}.json")),
            &json!({ "turns": turns }).to_string(),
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

    fn seen(&self, name: &str) -> PathBuf {
        self.root.join("seen").join(name)
    }

    fn start_with(&mut self, env: &[(&str, &str)]) {
        assert!(self.conductor.is_none());
        self.runs += 1;
        let log = std::fs::File::create(self.root.join(format!("fw-{}.log", self.runs))).unwrap();
        let child = self
            .cmd(FW)
            .envs(env.iter().copied())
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

    fn start(&mut self) {
        self.start_with(&[]);
    }

    fn plan(&self) {
        let out = self.fw(&["plan", "plan.weave"]);
        assert!(out.status.success(), "{out:?}\n{}", self.logs());
    }

    /// The conductor dies by itself (SIGKILL from a fault point).
    fn died(&mut self, secs: u64) {
        let mut c = self.conductor.take().expect("a conductor runs");
        let deadline = Instant::now() + Duration::from_secs(secs);
        while c.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the conductor did not die\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&mut self) {
        let out = self.fw(&["stop"]);
        assert!(out.status.success(), "{out:?}");
        self.conductor.take().unwrap().wait().unwrap();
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
            out.push_str(
                &std::fs::read_to_string(self.root.join(format!("fw-{n}.log"))).unwrap_or_default(),
            );
        }
        let logs = self.root.join(".fw/logs");
        for e in std::fs::read_dir(logs).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "log") {
                let text = std::fs::read_to_string(e.path()).unwrap_or_default();
                let tail: Vec<&str> = text.lines().rev().take(40).collect();
                out.push_str(&format!("\n== {}\n", e.path().display()));
                out.extend(tail.into_iter().rev().map(|l| format!("{l}\n")));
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
                "timed out waiting for {what}: {:#?}\n{}",
                self.status(),
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn finished(&self, secs: u64) -> Value {
        self.wait("every session landed", secs, |s| s["finished"] == true)
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join(".fw/fw.db")).unwrap()
    }

    /// The result rows of program answers.
    fn rows(&self) -> Vec<Row> {
        self.all_rows()
            .into_iter()
            .filter(|r| !r.outcome.starts_with("task "))
            .collect()
    }

    /// The result rows of each task's check after its session landed.
    fn checks_of(&self, task: &str) -> Vec<Row> {
        self.all_rows()
            .into_iter()
            .filter(|r| r.task == task && r.outcome.starts_with("task "))
            .collect()
    }

    fn all_rows(&self) -> Vec<Row> {
        self.db()
            .prepare("SELECT task, attempt, outcome, grp, reason FROM results ORDER BY id")
            .unwrap()
            .query_map([], |r| {
                Ok(Row {
                    task: r.get(0)?,
                    attempt: r.get(1)?,
                    outcome: r.get(2)?,
                    group: r.get(3)?,
                    reason: r.get(4)?,
                })
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn rows_of(&self, task: &str) -> Vec<Row> {
        self.rows().into_iter().filter(|r| r.task == task).collect()
    }

    /// The group each session landed in.
    fn landed(&self) -> BTreeMap<String, i64> {
        self.rows()
            .into_iter()
            .filter(|r| r.outcome == "landed")
            .map(|r| (r.task, r.group.expect("a landing names its group")))
            .collect()
    }

    /// Every landing commit on main names its group and has a passing gate
    /// record for exactly the tree it holds; returns (commit, group).
    fn landings(&self) -> Vec<(String, i64)> {
        let log = self.git(&[
            "log",
            "--first-parent",
            "--format=%H %(trailers:key=Fw-Group,valueonly,separator=)",
            "main",
        ]);
        let db = self.db();
        let mut out = Vec::new();
        for line in log.lines() {
            let mut words = line.split_whitespace();
            let sha = words.next().unwrap().to_string();
            let Some(group) = words.next() else { continue };
            let group: i64 = group.parse().unwrap();
            let head = self.git(&["rev-parse", &format!("{sha}^2")]);
            let passed: i64 = db
                .query_row(
                    "SELECT count(*) FROM tree_gates WHERE grp = ?1 AND sha = ?2 AND pass = 1",
                    rusqlite::params![group, head],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                passed >= 1,
                "landing {sha} of group {group} has no passing gate"
            );
            out.push((sha, group));
        }
        let groups: Vec<i64> = out.iter().map(|l| l.1).collect();
        let mut unique = groups.clone();
        unique.dedup();
        assert_eq!(unique, groups, "a group landed twice");
        out
    }

    fn main_file(&self, path: &str) -> String {
        self.git(&["show", &format!("main:{path}")])
    }

    fn session<'a>(s: &'a Value, name: &str) -> &'a Value {
        s["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == name)
            .unwrap_or_else(|| panic!("no session {name}: {s:#}"))
    }
}

/// Every test ends its conductor and panes, passing or not: the conductor,
/// every process of this sandbox (crews carry its state dir, the rest name
/// it on their command line) and, in rex, the session's blocks.
impl Drop for Run {
    fn drop(&mut self) {
        if let Some(mut c) = self.conductor.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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
        if let Some((bin, endpoint)) = &self.rex
            && let Ok(root) = self.root.canonicalize()
        {
            let session = fw_proc::pane::Rex::for_state_dir(&root.join(".fw")).session;
            let _ = Command::new(bin)
                .env("REX_SERVER", endpoint)
                .env("REX_AUTOSTART", "false")
                .args(["kill", &session])
                .output();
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

/// Plan tasks of `size` 400, one per session (the packer fills a session to
/// about 450 lines).
fn plan(tasks: &[&str]) -> String {
    let mut out = String::from("plan tree\nstage 1\n");
    for t in tasks {
        out.push_str(&format!(
            "  task {t} touches tests/{t}.rs src/lib.rs size 400 budget 3\n"
        ));
    }
    out
}

/// Holds the tree with the slow crew's gate, then lets the other crews send.
fn release_when_slow_gates(run: &Run) {
    run.wait("the slow crew's gate", 120, |s| {
        s["tree"]["group"] == 1 && s["tree"]["stage"] == "gating"
    });
    run.touch("go");
}

/// Three crews send while another group gates: their programs form one
/// group, one commit each, gated once, landed in one move of main.
#[test]
fn three_programs_land_in_one_group() {
    let mut run = Run::new(Pane::Headless, 4, &plan(&["slow", "a", "b", "c"]));
    run.script(
        "slow",
        &[turn(&[], try_(&new_file("tests/slow.rs", &slow())))],
    );
    for c in ["a", "b", "c"] {
        let program = new_file(&format!("tests/{c}.rs"), &passing(c));
        run.script(c, &[turn(&[run.wait_flag("go")], try_(&program))]);
    }
    run.start();
    run.plan();
    release_when_slow_gates(&run);
    let s = run.finished(150);
    for name in ["slow", "a", "b", "c"] {
        let t = Run::session(&s, name);
        assert_eq!(t["phase"], "Done", "{t}");
        assert_eq!(t["at"], "Landed", "{t}");
    }
    let landed = run.landed();
    assert_eq!(landed["slow"], 1, "{landed:?}");
    assert!(
        landed["a"] == landed["b"] && landed["b"] == landed["c"] && landed["a"] > 1,
        "{landed:?}"
    );
    let landings = run.landings();
    assert_eq!(landings.len(), 2, "{landings:?}");
    // The group's landing commit holds one commit per crew.
    let (sha, _) = &landings[0];
    let crews = run.git(&["log", "--format=%an", &format!("{sha}^1..{sha}^2")]);
    let mut crews: Vec<&str> = crews.lines().collect();
    crews.sort_unstable();
    assert_eq!(crews, ["a", "b", "c"]);
    for c in ["a", "b", "c"] {
        assert!(
            run.main_file(&format!("tests/{c}.rs"))
                .contains(&format!("fn {c}()"))
        );
    }
    run.stop();
}

/// Small tasks share one session (the packer's default: about 450 lines),
/// whose brief lists them in order; one program lands both, its result row
/// carrying the model calls its hooks counted: the turn that sent it ends
/// after it landed, and its count still lands on that row. `fw status`
/// shows the crew's state and the tree's stage.
#[test]
fn small_tasks_share_one_session_and_count_calls() {
    let mut run = Run::new(
        Pane::Headless,
        2,
        "plan small\nstage 1\n  task p touches tests/p.rs\n  task q touches tests/q.rs\n",
    );
    write(&run.root.join("p.md"), "Add test p.\n");
    let program = format!(
        "{}{}",
        new_file("tests/p.rs", &passing("p")),
        new_file("tests/q.rs", &passing("q"))
    );
    write(&run.root.join("pq.program"), &program);
    let brief = format!("cat .fw/briefs/p+q.md > {}", run.seen("brief").display());
    let send = format!(
        "fw try {} > {}",
        run.root.join("pq.program").display(),
        run.seen("answer").display()
    );
    run.script("p+q", &[turn(&[brief, send], json!("end"))]);
    run.start();
    run.plan();
    let s = run.finished(120);
    let tasks = s["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{s:#}");
    assert_eq!(
        tasks[0]["tasks"],
        json!([{"id": "p", "state": "done", "why": ""}, {"id": "q", "state": "done", "why": ""}])
    );
    assert_eq!(s["tree"]["stage"], "idle");
    let brief = std::fs::read_to_string(run.seen("brief")).unwrap();
    assert!(brief.contains("# Session `p+q`: 2 tasks"), "{brief}");
    assert!(brief.contains("Add test p.") && brief.find("## Task `p`") < brief.find("## Task `q`"));
    assert!(brief.contains("fw try <<'PROGRAM'"), "{brief}");
    let calls = || -> Option<i64> {
        run.db()
            .query_row(
                "SELECT calls FROM results WHERE outcome = 'landed'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while calls().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(calls(), Some(1));
    let text = String::from_utf8(run.fw(&["status"]).stdout).unwrap();
    assert!(
        text.contains("tree idle") && text.contains("Landed"),
        "{text}"
    );
    run.landings();
    run.stop();
}

/// A program whose anchor is not in main comes back with the nearest
/// current text and keeps its edits that fit; the correction alone lands
/// both. Before it, `fw run` answers with the command's output on main plus
/// the program, and main does not move.
fn misfit_then_correction(pane: Pane) {
    let mut run = Run::new(pane, 1, &plan(&["fix"]));
    let good = "pub fn one() -> u32 {\n    1\n}";
    let with_two = "pub fn one() -> u32 {\n    1\n}\n\npub fn two() -> u32 {\n    2\n}";
    let wrong = "pub fn one() -> u32 {\n    2\n}";
    let test = "#[test]\nfn fix() {\n    assert_eq!(tiny::two(), 2);\n}\n";
    let first = format!(
        "{}{}",
        new_file("tests/fix.rs", test),
        edit("src/lib.rs", wrong, with_two)
    );
    let probe = edit("src/lib.rs", good, with_two);
    write(&run.root.join("probe.program"), &probe);
    let fw_run = format!(
        "fw run 'grep -n two src/lib.rs' {} > {} || true",
        run.root.join("probe.program").display(),
        run.seen("run.txt").display()
    );
    run.script(
        "fix",
        &[
            turn(&[fw_run, run.wait_flag("tried")], try_(&first)),
            turn(&[], try_(&edit("src/lib.rs", good, with_two))),
        ],
    );
    run.start();
    let main = run.git(&["rev-parse", "main"]);
    run.plan();
    let deadline = Instant::now() + Duration::from_secs(120);
    while !run.seen("run.txt").exists()
        || std::fs::metadata(run.seen("run.txt")).unwrap().len() == 0
    {
        assert!(
            Instant::now() < deadline,
            "fw run gave no answer\n{}",
            run.logs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let said = std::fs::read_to_string(run.seen("run.txt")).unwrap();
    assert!(
        said.contains("[exit 0]") && said.contains("pub fn two()"),
        "{said}"
    );
    assert_eq!(run.git(&["rev-parse", "main"]), main, "fw run moved main");
    assert!(!run.main_file("src/lib.rs").contains("two"));
    run.touch("tried");
    let s = run.finished(150);
    assert_eq!(Run::session(&s, "fix")["at"], "Landed");
    let rows = run.rows_of("fix");
    let back = rows
        .iter()
        .find(|r| r.outcome == "back")
        .expect("a back row");
    assert!(
        back.reason.contains("Nearest now:") && back.reason.contains("pub fn one() -> u32 {"),
        "{back:?}"
    );
    assert_eq!(
        rows.iter().filter(|r| r.outcome == "landed").count(),
        1,
        "{rows:?}"
    );
    // The edit that fit (the new test) was kept and landed with the fix.
    assert!(run.main_file("tests/fix.rs").contains("tiny::two()"));
    assert!(run.main_file("src/lib.rs").contains("pub fn two()"));
    assert_eq!(run.landings().len(), 1);
    run.stop();
}

#[test]
fn a_misfit_comes_back_with_the_nearest_text_and_its_correction_lands() {
    misfit_then_correction(Pane::Headless);
}

#[test]
fn a_misfit_comes_back_and_its_correction_lands_in_rex_panes() {
    if rex_or_skip("a_misfit_comes_back_and_its_correction_lands_in_rex_panes") {
        misfit_then_correction(Pane::Rex);
    }
}

/// A compile error in a group of three: blame names the crew whose lines
/// the error points at; it alone comes back, and the others land without
/// it. Its correction lands later.
#[test]
fn a_compile_error_blames_its_crew_and_the_others_land() {
    let mut run = Run::new(Pane::Headless, 4, &plan(&["slow", "x", "y", "z"]));
    run.script(
        "slow",
        &[turn(&[], try_(&new_file("tests/slow.rs", &slow())))],
    );
    let broken =
        "#[test]\nfn x() {\n    let v: u32 = \"no\";\n    assert_eq!(tiny::one(), v);\n}\n";
    run.script(
        "x",
        &[
            turn(
                &[run.wait_flag("go")],
                try_(&new_file("tests/x.rs", broken)),
            ),
            turn(
                &[],
                try_(&edit(
                    "tests/x.rs",
                    "    let v: u32 = \"no\";",
                    "    let v: u32 = 1;",
                )),
            ),
        ],
    );
    for c in ["y", "z"] {
        let program = new_file(&format!("tests/{c}.rs"), &passing(c));
        run.script(c, &[turn(&[run.wait_flag("go")], try_(&program))]);
    }
    run.start();
    run.plan();
    release_when_slow_gates(&run);
    run.finished(180);
    let x = run.rows_of("x");
    assert_eq!(x[0].outcome, "back", "{x:?}");
    assert!(x[0].reason.contains("tests/x.rs"), "{x:?}");
    let landed = run.landed();
    assert_eq!(landed["y"], landed["z"], "{landed:?}");
    assert!(landed["x"] > landed["y"], "{landed:?}");
    for c in ["y", "z"] {
        assert!(run.rows_of(c).iter().all(|r| r.outcome == "landed"));
    }
    assert!(run.main_file("tests/x.rs").contains("let v: u32 = 1;"));
    run.landings();
    run.stop();
}

/// A red test that passes when run again alone is a flake: the group lands,
/// and its gate records show the red run and the passing reruns.
#[test]
fn a_flaky_test_run_again_alone_lands_the_group() {
    let mut run = Run::new(Pane::Headless, 1, &plan(&["f"]));
    let marker = run.root.join("flaky-marker").display().to_string();
    let test = format!(
        "#[test]\nfn flaky() {{\n    let marker = std::path::Path::new({marker:?});\n    if !marker.exists() {{\n        std::fs::write(marker, \"\").unwrap();\n        panic!(\"first run\");\n    }}\n}}\n"
    );
    run.script("f", &[turn(&[], try_(&new_file("tests/f.rs", &test)))]);
    run.start();
    run.plan();
    run.finished(120);
    assert_eq!(
        run.rows_of("f")
            .iter()
            .map(|r| r.outcome.as_str())
            .collect::<Vec<_>>(),
        ["landed"]
    );
    let gates: Vec<(i64, String)> = run
        .db()
        .prepare("SELECT pass, reason FROM tree_gates WHERE grp = 1 ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(gates.len(), 2, "{gates:?}");
    assert_eq!(gates[0].0, 0);
    assert_eq!(gates[1], (1, "red tests passed alone: flaky".to_string()));
    run.landings();
    run.stop();
}

/// Three red answers: the crew is stuck, its session parks on a need for
/// the captain, and after the captain's rung the need climbs to you.
#[test]
fn three_reds_make_a_crew_stuck_and_the_captain_hears() {
    let mut run = Run::new(Pane::Headless, 1, &plan(&["s"]));
    let red = |n: u32| {
        let test = format!("#[test]\nfn s{n}() {{\n    assert_eq!(tiny::one(), 2);\n}}\n");
        new_file("tests/s.rs", &test)
    };
    let turns: Vec<Value> = (1..=3).map(|n| turn(&[], try_(&red(n)))).collect();
    run.script("s", &turns);
    run.start();
    run.plan();
    let s = run.wait("the stuck crew's need", 150, |s| {
        s["needs"].as_array().is_some_and(|n| !n.is_empty())
    });
    let need = &s["needs"][0];
    assert_eq!(need["from"], "s");
    assert_eq!(need["to"], "captain");
    assert!(
        need["question"].as_str().unwrap().contains("is stuck"),
        "{need}"
    );
    assert_eq!(Run::session(&s, "s")["at"], "Stuck");
    assert!(s["inbox"]["captain"].as_u64().unwrap() >= 1, "{s}");
    let rows = run.rows_of("s");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|r| r.outcome == "back"), "{rows:?}");
    assert!(run.landings().is_empty());
    assert!(run.fw(&["clock", "--advance", "601"]).status.success());
    let s = run.wait("the need to climb to you", 10, |s| {
        s["needs"][0]["to"] == "you"
    });
    assert_eq!(s["inbox"]["you"], 1, "{s}");
    run.stop();
}

/// The plan of two small tasks one session holds, each with its own file.
const TWO: &str = "plan two\nstage 1\n  task p touches tests/p.rs\n  task q touches tests/q.rs\n";

/// A session of two tasks lands a program for one: the conductor checks
/// each task on the new main, so only that one is done. The session works
/// on, its `fw try` saying which task is open and why, and `fw status` shows
/// each task's state; its second program completes the other, and only then
/// is the session done.
#[test]
fn a_landing_completes_only_the_tasks_its_check_proves() {
    let mut run = Run::new(Pane::Headless, 1, TWO);
    write(
        &run.root.join("p.program"),
        &new_file("tests/p.rs", &passing("p")),
    );
    write(
        &run.root.join("q.program"),
        &new_file("tests/q.rs", &passing("q")),
    );
    let send = |n: &str| {
        format!(
            "fw try {} > {}",
            run.root.join(format!("{n}.program")).display(),
            run.seen(n).display()
        )
    };
    let (p, q) = (send("p"), send("q"));
    run.script(
        "p+q",
        &[
            turn(&[p], json!("end")),
            turn(&[run.wait_flag("q-go"), q], json!("end")),
        ],
    );
    run.start();
    run.plan();
    let s = run.wait("p done and q open", 150, |s| {
        s["tasks"][0]["tasks"][1]["state"] == "open" && s["tasks"][0]["tasks"][0]["state"] == "done"
    });
    let session = Run::session(&s, "p+q");
    assert_eq!(session["phase"], "Building", "{session}");
    assert_eq!(session["at"], "Working", "{session}");
    assert_eq!(session["returns"], 0, "{session}");
    let why = session["tasks"][1]["why"].as_str().unwrap();
    assert!(why.contains("no new or changed test ran"), "{why}");
    let said = std::fs::read_to_string(run.seen("p")).unwrap();
    assert!(
        said.contains("1 of 2 tasks are still open")
            && said.contains("- `q`: no new or changed test ran"),
        "{said}"
    );
    let text = String::from_utf8(run.fw(&["status"]).stdout).unwrap();
    assert!(text.contains("p              done"), "{text}");
    assert!(
        text.contains("q              open     no new or changed test ran"),
        "{text}"
    );
    let outcomes = |task: &str| -> Vec<String> {
        run.checks_of(task).into_iter().map(|r| r.outcome).collect()
    };
    assert_eq!(outcomes("p"), ["task done"]);
    assert_eq!(outcomes("q"), ["task open"]);
    run.touch("q-go");
    let s = run.finished(150);
    let session = Run::session(&s, "p+q");
    assert_eq!(session["phase"], "Done", "{session}");
    assert_eq!(session["at"], "Landed", "{session}");
    assert_eq!(outcomes("q"), ["task open", "task done"]);
    let said = std::fs::read_to_string(run.seen("q")).unwrap();
    assert!(
        said.starts_with("landed: every task of your session is done (p, q)"),
        "{said}"
    );
    assert_eq!(run.landings().len(), 2);
    run.stop();
}

/// A test the session adds in one task's files never completes another
/// task: three landings that leave the open task as it was count as three
/// red answers, and the session is stuck for the captain.
#[test]
fn landings_that_leave_a_task_open_three_times_make_the_session_stuck() {
    let mut run = Run::new(Pane::Headless, 1, TWO);
    let more = |n: u32, before: &str| {
        let body = "    assert_eq!(tiny::one(), 1);\n}\n\n#[test]\n";
        edit(
            "tests/p.rs",
            &format!("fn {before}() {{"),
            &format!("fn p{n}() {{\n{body}fn {before}() {{"),
        )
    };
    run.script(
        "p+q",
        &[
            turn(&[], try_(&new_file("tests/p.rs", &passing("p")))),
            turn(&[], try_(&more(2, "p"))),
            turn(&[], try_(&more(3, "p2"))),
            turn(&[], try_(&more(4, "p3"))),
        ],
    );
    run.start();
    run.plan();
    let s = run.wait("the stuck session's need", 240, |s| {
        s["needs"].as_array().is_some_and(|n| !n.is_empty())
    });
    let session = Run::session(&s, "p+q");
    assert_eq!(session["at"], "Stuck", "{session}");
    assert_eq!(session["phase"], "Building", "{session}");
    let need = &s["needs"][0];
    assert_eq!(need["to"], "captain");
    let question = need["question"].as_str().unwrap();
    assert!(
        question.contains("is stuck") && question.contains("- `q`: no new or changed test ran"),
        "{question}"
    );
    let outcomes: Vec<String> = run.checks_of("q").into_iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, ["task open"; 4]);
    assert_eq!(run.landings().len(), 4);
    assert!(run.main_file("tests/p.rs").contains("fn p4()"));
    run.stop();
}

/// A conductor that panics (here its tree lane, as a round starts) says
/// why, where and in which thread, on stderr and in its own log, and exits
/// rather than waiting for a lane that is gone.
#[test]
fn a_conductor_that_panics_says_why_and_exits() {
    let mut run = Run::new(Pane::Headless, 1, &plan(&["k"]));
    run.script(
        "k",
        &[turn(&[], try_(&new_file("tests/k.rs", &passing("k"))))],
    );
    run.start_with(&[("FW_KILL_AT", "panic:compose")]);
    run.plan();
    run.died(120);
    let stderr = std::fs::read_to_string(run.root.join("fw-1.log")).unwrap();
    let log = std::fs::read_to_string(run.root.join(".fw/logs/conductor.log")).unwrap();
    for text in [&stderr, &log] {
        assert!(
            text.contains(
                "the conductor panicked in thread `tree lane` at crates/fw/src/treelane.rs"
            ) && text.contains("fault injected at compose"),
            "{text}"
        );
    }
}

/// A full disk at the gate is the machine's failure, not the crew's: no
/// red answer is charged and the program waits, the captain hears, and
/// `fw retry` lands it. With `build_cap_gb = 0` the tree's build folder is
/// wiped between gates.
#[test]
fn a_full_disk_charges_no_crew_and_waits_for_a_retry() {
    let mut run = Run::new(Pane::Headless, 1, &plan(&["k", "m"]));
    let toml = std::fs::read_to_string(run.root.join("fw.toml")).unwrap();
    let full = run.flag("full");
    let lint = format!(
        "lint = \"if [ -e {full} ]; then echo 'error: could not write: No space left on device (os error 28)'; exit 101; fi; cargo clippy -q --all-targets -- -D warnings\"\nbuild_cap_gb = 0"
    );
    let toml = toml.replace(
        "lint = \"cargo clippy -q --all-targets -- -D warnings\"",
        &lint,
    );
    write(&run.root.join("fw.toml"), &toml);
    run.touch("full");
    for c in ["k", "m"] {
        let program = new_file(&format!("tests/{c}.rs"), &passing(c));
        run.script(c, &[turn(&[], try_(&program))]);
    }
    run.start();
    run.plan();
    let s = run.wait("the broken tree", 120, |s| s["tree"]["broken"].is_string());
    assert!(
        s["tree"]["broken"]
            .as_str()
            .unwrap()
            .contains("No space left on device"),
        "{s:#}"
    );
    let k = Run::session(&s, "k");
    assert_eq!(
        (k["at"].as_str(), k["returns"].as_u64()),
        (Some("Sent"), Some(0)),
        "{k}"
    );
    assert!(
        run.rows_of("k").is_empty(),
        "the crew was answered: {:?}",
        run.rows_of("k")
    );
    let told: i64 = run
        .db()
        .query_row(
            "SELECT count(*) FROM messages WHERE \"to\" = 'captain' AND body LIKE '%The one tree is broken%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told, 1);
    std::fs::remove_file(&full).unwrap();
    assert!(run.fw(&["retry"]).status.success());
    run.finished(180);
    let outcomes: Vec<String> = run.rows_of("k").into_iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, ["landed"]);
    assert_eq!(run.landings().len(), 2);
    let stderr = std::fs::read_to_string(run.root.join("fw-1.log")).unwrap();
    assert!(
        stderr.contains("the tree's build folder was over 0 GB: wiped"),
        "{stderr}"
    );
    run.stop();
}

/// A SIGKILL at `point` (see `FW_KILL_AT`) and a restart: main is probed,
/// the crew's waiting `fw try` gets its answer, and the work landed once.
fn killed_at(point: &str) -> Run {
    let mut run = Run::new(Pane::Headless, 1, &plan(&["k"]));
    let answer = run.seen("k.answer").display().to_string();
    let program = new_file("tests/k.rs", &passing("k"));
    write(&run.root.join("k.program"), &program);
    let send = format!(
        "fw try {} > {answer} || true",
        run.root.join("k.program").display()
    );
    run.script("k", &[turn(&[send], json!("end"))]);
    run.start_with(&[("FW_KILL_AT", point)]);
    run.plan();
    run.died(120);
    run.start();
    let s = run.finished(120);
    assert_eq!(
        Run::session(&s, "k")["launches"],
        1,
        "the crew was relaunched"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !std::fs::read_to_string(&answer)
        .unwrap_or_default()
        .starts_with("landed: every task of your session is done")
    {
        assert!(
            Instant::now() < deadline,
            "the crew never heard landed\n{}",
            run.logs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let rows = run.rows_of("k");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].outcome, "landed");
    let landings = run.landings();
    assert_eq!(landings.len(), 1, "{landings:?}");
    assert!(run.main_file("tests/k.rs").contains("fn k()"));
    run
}

#[test]
fn a_kill_between_green_and_advance_lands_once() {
    let mut run = killed_at("advance");
    // Main had not moved: the group was gated again after the restart.
    let gates: i64 = run
        .db()
        .query_row("SELECT count(*) FROM tree_gates WHERE pass = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(gates, 2);
    run.stop();
}

#[test]
fn a_kill_between_advance_and_landed_lands_once() {
    let mut run = killed_at("landed");
    // Main had moved: the restart's probe settled it, with no second gate.
    let gates: i64 = run
        .db()
        .query_row("SELECT count(*) FROM tree_gates", [], |r| r.get(0))
        .unwrap();
    assert_eq!(gates, 1);
    run.stop();
}

/// A crew whose session dies while its program waits is started again:
/// the waiting program is withdrawn, and the new session's program lands.
#[test]
fn a_relaunch_withdraws_the_old_sessions_program() {
    let mut run = Run::new(Pane::Headless, 2, &plan(&["slow", "w"]));
    run.script(
        "slow",
        &[turn(&[], try_(&new_file("tests/slow.rs", &slow())))],
    );
    let v1 = new_file("tests/w.rs", &passing("w1"));
    write(&run.root.join("w1.program"), &v1);
    let send_and_die = format!(
        "(fw try {} > {} 2>&1 &) ; sleep 1",
        run.root.join("w1.program").display(),
        run.seen("w1.answer").display()
    );
    run.script(
        "w",
        &[
            turn(&[run.wait_flag("go"), send_and_die], json!({"exit": 3})),
            turn(&[], try_(&new_file("tests/w.rs", &passing("w2")))),
        ],
    );
    run.start();
    run.plan();
    release_when_slow_gates(&run);
    let s = run.finished(150);
    assert_eq!(Run::session(&s, "w")["epoch"], 2, "{s:#}");
    let outcomes: Vec<(i64, String)> = run
        .rows_of("w")
        .into_iter()
        .filter(|r| r.outcome != "exited")
        .map(|r| (r.attempt, r.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [(1, "withdrawn".to_string()), (2, "landed".to_string())]
    );
    let w = run.main_file("tests/w.rs");
    assert!(w.contains("fn w2()") && !w.contains("fn w1()"), "{w}");
    run.landings();
    run.stop();
}
