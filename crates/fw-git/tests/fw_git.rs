//! Integration tests on real temporary git repos. The project under test is a
//! shell "test suite": `check.sh` counts `#[test]` lines in src/lib.rs and
//! fails when any file under src/ says FAIL.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use fw_git::gate::{
    Cancel, Exec, Gate, GateResult, Refusal, TestCounter, changed_tests, expand_globs, gate, infra,
    passed_tests, run_output, strip_ansi,
};
use fw_git::queue::{Batch, Merged, Queue, Rebase};
use fw_git::slots::{Pool, Repo};
use fw_git::tree::{failing_tests, locations};
use fw_git::{Error, MAIN, NEXT, env};
use tempfile::TempDir;

const CHECK: &str = r#"n=$(grep -c '#\[test\]' src/lib.rs)
if grep -rq FAIL src; then echo 'test result: FAILED. 0 passed'; exit 1; fi
echo "test result: ok. $n passed"
"#;
const LIB: &str =
    "#[test]\nfn a() {\n    assert!(true);\n}\n\n#[test]\nfn b() {\n    assert_eq!(1, 1);\n}\n";

fn sh(dir: &Path, cmd: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(dir: &Path, file: &str, content: &str) {
    let path = dir.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn commit(dir: &Path, file: &str, content: &str, msg: &str) -> String {
    write(dir, file, content);
    sh(
        dir,
        &format!("git add -A && git commit -q -m '{msg}' && git rev-parse HEAD"),
    )
}

fn repo(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    sh(
        &dir,
        "git init -q -b main && git config user.name t && git config user.email t@t \
         && git config commit.gpgsign false",
    );
    write(&dir, "check.sh", CHECK);
    write(&dir, ".gitignore", "target/\n*.log\n");
    write(&dir, "tests/it.rs", "#[test]\nfn it() {}\n");
    write(&dir, "README", "readme\n");
    commit(&dir, "src/lib.rs", LIB, "init");
    dir
}

/// A repo with branch `t` checked out, one commit of `file` ahead of main.
fn task_repo(file: &str, content: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    sh(&dir, "git checkout -q -b t");
    commit(&dir, file, content, "change");
    (tmp, dir)
}

fn exec(timeout: Duration) -> Exec {
    Exec {
        timeout,
        env: Vec::new(),
        log: None,
        cancel: None,
    }
}

/// A run whose job a newer one made stale ends at once, like a timed-out
/// run; one of the newer job runs on.
#[test]
fn a_cancelled_run_ends_early() {
    let tmp = TempDir::new().unwrap();
    let upto = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let job = |job| Exec {
        cancel: Some(Cancel {
            upto: upto.clone(),
            job,
        }),
        ..exec(Duration::from_secs(30))
    };
    let raise = upto.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        raise.store(1, std::sync::atomic::Ordering::SeqCst);
    });
    let start = Instant::now();
    let (run, _) = run_output(tmp.path(), "sleep 20", &job(1), None).unwrap();
    canceller.join().unwrap();
    assert!(run.timed_out && run.exit.is_none(), "{run:?}");
    assert!(start.elapsed() < Duration::from_secs(10));
    let (run, out) = run_output(tmp.path(), "echo on", &job(2), None).unwrap();
    assert!(run.ok() && out.contains("on"), "{run:?}");
}

fn claim(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

fn gate_with(
    dir: &Path,
    claim: &BTreeSet<String>,
    verify: &str,
    timeout: Duration,
    tests: &TestCounter,
) -> GateResult {
    let exec = exec(timeout);
    gate(
        dir,
        MAIN,
        &Gate {
            verify,
            exec: &exec,
            claim,
            tests,
            require_new_test: false,
        },
    )
    .unwrap()
}

fn run_gate(dir: &Path, claimed: &[&str]) -> GateResult {
    gate_with(
        dir,
        &claim(claimed),
        "sh check.sh",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    )
}

#[test]
fn gate_passes_a_real_change() {
    let (_tmp, dir) = task_repo("src/lib.rs", &format!("{LIB}\n#[test]\nfn c() {{}}\n"));
    let r = run_gate(&dir, &["src/lib.rs"]);
    assert!(r.pass(), "{r:?}");
    assert_eq!(r.runs.len(), 1);
    assert_eq!(r.runs[0].tests, Some(3));
    assert_eq!(r.head, sh(&dir, "git rev-parse HEAD"));
    assert_eq!(r.base, sh(&dir, "git rev-parse main"));
    assert!(r.runs[0].tail.contains("test result: ok. 3 passed"));
}

/// The tests a diff adds or changes, by function name: a changed body, a new
/// test, an attribute with a path, a Python test; not an untouched test or
/// a changed helper.
#[test]
fn changed_tests_are_the_ones_the_diff_adds_or_touches() {
    let changed_lib = "#[test]\nfn a() {\n    assert!(true);\n}\n\n#[test]\nfn b() {\n    assert_eq!(2, 2);\n}\n\n\
        fn helper() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[tokio::test]\n    async fn d() {\n        \
        let s = \"}\";\n        assert_eq!(s, \"}\");\n    }\n\n    #[test]\n    #[should_panic]\n    fn e() {\n        \
        panic!(\"{{\");\n    }\n}\n";
    let (_tmp, dir) = task_repo("src/lib.rs", changed_lib);
    commit(
        &dir,
        "py/test_x.py",
        "def test_f():\n    assert True\n\nx = 1\n",
        "py",
    );
    let names = changed_tests(&dir, MAIN, "HEAD").unwrap();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(names, ["b", "d", "e", "test_f"]);
    // A test whose only change is a deleted line counts too.
    let base = sh(&dir, "git rev-parse HEAD");
    commit(
        &dir,
        "src/lib.rs",
        &changed_lib.replace("        let s = \"}\";\n", ""),
        "cut",
    );
    assert!(changed_tests(&dir, &base, "HEAD").unwrap().contains("d"));
    assert!(changed_tests(&dir, "HEAD", "HEAD").unwrap().is_empty());
}

#[test]
fn passed_tests_are_cargos_ok_lines() {
    let out = "running 3 tests\ntest a ... ok\ntest m::tests::b ... FAILED\n\
        test m::c - should panic ... ok\ntest d ... ignored\ntest result: ok. 2 passed\n";
    assert_eq!(passed_tests(out), ["a", "m::c"]);
}

/// cargo's output under `CARGO_TERM_COLOR=always`.
const COLORED: &str = "\x1b[0m\x1b[1m\x1b[38;5;9merror[E0425]\x1b[0m\x1b[0m\x1b[1m: cannot find value `nowhere`\x1b[0m\n\
    \x1b[0m  \x1b[0m\x1b[0m\x1b[1m\x1b[38;5;12m--> \x1b[0m\x1b[0msrc/lib.rs:10:10\x1b[0m\n\
    test a ... \x1b[32mok\x1b[0m\n\
    test m::c ... \x1b[31mFAILED\x1b[0m\n\
    \x1b]8;;file:///x\x07link\x1b]8;;\x1b\\\x1b[K\n\
    ---- m::c stdout ----\n\
    thread 'm::c' panicked at src/m.rs:4:9:\n\
    test result: \x1b[31mFAILED\x1b[0m. 1 passed; 1 failed\n";

#[test]
fn strip_ansi_leaves_the_plain_text() {
    let plain = strip_ansi(COLORED);
    assert!(!plain.contains('\x1b'), "{plain:?}");
    assert!(
        plain.starts_with("error[E0425]: cannot find value `nowhere`\n  --> src/lib.rs:10:10\n")
    );
    assert!(plain.contains("\nlink\n"));
    assert_eq!(strip_ansi("a\x1b(Bb\x1b7c\x1b"), "abc");
    assert_eq!(strip_ansi("plain ✓ text\n"), "plain ✓ text\n");
}

/// A run's captured output is plain text whatever colors the command
/// printed, so every parser of it reads colored cargo output.
#[test]
fn a_runs_output_is_parsed_without_its_colors() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("colored"), COLORED).unwrap();
    let (run, out) = run_output(
        tmp.path(),
        "cat colored",
        &exec(Duration::from_secs(20)),
        Some(&TestCounter::cargo()),
    )
    .unwrap();
    assert_eq!(out, strip_ansi(COLORED));
    assert!(!run.tail.contains('\x1b'));
    assert_eq!(run.passed, ["a"]);
    assert_eq!(run.tests, Some(1));
    assert_eq!(
        locations(&out),
        [("src/lib.rs".to_owned(), 10), ("src/m.rs".to_owned(), 4)]
    );
    assert_eq!(failing_tests(&out), ["m::c"]);
}

/// With `require_new_test`, a green verify that ran only tests the diff did
/// not add or change is refused, saying so; one that ran a new test passes.
#[test]
fn a_gate_needs_a_new_or_changed_test_to_have_run() {
    let (_tmp, dir) = task_repo(
        "src/lib.rs",
        &format!("{LIB}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn c() {{}}\n}}\n"),
    );
    let exec = exec(Duration::from_secs(20));
    let gate_ran = |verify: &str| {
        gate(
            &dir,
            MAIN,
            &Gate {
                verify,
                exec: &exec,
                claim: &claim(&["src/lib.rs"]),
                tests: &TestCounter::cargo(),
                require_new_test: true,
            },
        )
        .unwrap()
    };
    let old = gate_ran("echo 'test a ... ok'; echo 'test result: ok. 1 passed'");
    assert_eq!(old.reason, Some(Refusal::NoNewTest));
    assert!(
        Refusal::NoNewTest
            .to_string()
            .contains("no new or changed test ran")
    );
    let new = gate_ran("echo 'test tests::c ... ok'; echo 'test result: ok. 1 passed'");
    assert!(new.pass(), "{new:?}");
}

/// Runs the machine failed are told from runs the work failed.
#[test]
fn infra_names_what_the_machine_failed() {
    let tmp = TempDir::new().unwrap();
    let run = |script: &str| {
        let (run, out) =
            run_output(tmp.path(), script, &exec(Duration::from_secs(20)), None).unwrap();
        infra(&run, &out)
    };
    let full =
        run("echo 'error: could not write: No space left on device (os error 28)'; exit 101");
    assert!(full.unwrap().contains("No space left on device"));
    assert!(
        run("sh -c 'kill -9 $$'; exit $?")
            .unwrap()
            .contains("signal 9")
    );
    assert!(run("no-such-tool-here").is_some());
    assert_eq!(run("echo 'assertion failed'; exit 101"), None);
    assert_eq!(
        run("echo 'No space left on device'"),
        None,
        "a pass is the work's"
    );
}

#[test]
fn gate_refuses_an_empty_diff() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    commit(&dir, "README", "readme\n", "revert");
    let r = run_gate(&dir, &["README"]);
    assert_eq!(r.reason, Some(Refusal::EmptyDiff));
    assert!(r.runs.is_empty());
}

#[test]
fn gate_refuses_a_dirty_worktree_but_not_build_output() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    write(&dir, "target/debug/x", "built");
    write(&dir, "build.log", "ignored");
    assert!(run_gate(&dir, &["README"]).pass());
    write(&dir, "junk.txt", "untracked");
    let r = run_gate(&dir, &["README"]);
    assert_eq!(r.reason, Some(Refusal::Dirty(vec!["junk.txt".into()])));
}

#[test]
fn gate_refuses_a_verify_that_dirties_the_tree() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "echo more >> README; echo 'test result: ok. 1 passed'",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::Dirty(vec!["README".into()])));
}

/// A red verify that rewrites a tracked file and adds one leaves the slot
/// as it found it (build output kept) and names what it changed.
#[test]
fn a_verify_that_dirties_the_tree_is_put_back_after_the_gate() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "echo more >> README; echo x > new.txt; mkdir -p target; echo b > target/out; exit 1",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::Failed(Some(1))));
    assert_eq!(r.changed, ["README", "new.txt"]);
    assert_eq!(sh(&dir, "git status --porcelain --untracked-files=all"), "");
    assert_eq!(fs::read_to_string(dir.join("README")).unwrap(), "changed\n");
    assert!(dir.join("target/out").exists(), "build output kept");
}

/// With a log file set, each run appends its whole output there (the
/// summary keeps only the tail): both runs of a red verify.
#[test]
fn every_run_appends_its_whole_output_to_the_log() {
    let (tmp, dir) = task_repo("README", "changed\n");
    let log = tmp.path().join("logs/a/1-gate.log");
    let ex = Exec {
        log: Some(log.clone()),
        ..exec(Duration::from_secs(20))
    };
    let script = "seq 1 200; exit 3";
    let r = gate(
        &dir,
        MAIN,
        &Gate {
            verify: script,
            exec: &ex,
            claim: &claim(&["README"]),
            tests: &TestCounter::cargo(),
            require_new_test: false,
        },
    )
    .unwrap();
    assert_eq!(r.runs.len(), 2);
    assert_eq!(r.runs[0].tail.lines().count(), fw_git::gate::TAIL_LINES);
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("$ seq 1 200; exit 3\n").count(), 2, "{text}");
    assert_eq!(text.matches("\n1\n2\n3\n").count(), 2);
    assert_eq!(text.matches("# exit 3 after").count(), 2);
}

#[test]
fn gate_refuses_changes_outside_the_claim() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    commit(&dir, "src/new.rs", "fn x() {}\n", "more");
    let claimed = expand_globs(&dir, &["src/**"]).unwrap();
    let r = gate_with(
        &dir,
        &claimed,
        "sh check.sh",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::OutsideClaim(vec!["README".into()])));
}

#[test]
fn expand_globs_matches_tracked_files_only() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    commit(&dir, "src/deep/b.rs", "", "deep");
    write(&dir, "src/untracked.rs", "");
    assert_eq!(
        expand_globs(&dir, &["src/**"]).unwrap(),
        claim(&["src/deep/b.rs", "src/lib.rs"])
    );
    assert_eq!(
        expand_globs(&dir, &["src/*.rs"]).unwrap(),
        claim(&["src/lib.rs"])
    );
    assert_eq!(
        expand_globs(&dir, &["*.sh", "README"]).unwrap(),
        claim(&["README", "check.sh"])
    );
    assert!(expand_globs(&dir, &[]).unwrap().is_empty());
}

#[test]
fn gate_refuses_zero_tests_and_counts_with_a_custom_regex() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "echo built",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::ZeroTests));
    assert_eq!(r.runs.len(), 2, "a red run is re-run once");
    let counter = TestCounter::regex(r"(\d+) tests? passed").unwrap();
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "echo '2 tests passed'; echo '1 test passed'",
        Duration::from_secs(20),
        &counter,
    );
    assert!(r.pass(), "{r:?}");
    assert_eq!(r.runs[0].tests, Some(3));
    assert!(TestCounter::regex("(").is_err());
}

#[test]
fn gate_refuses_removed_tests_without_a_trailer() {
    let lib_minus_test = "#[test]\nfn a() {\n    assert!(true);\n}\n";
    let (_tmp, dir) = task_repo("src/lib.rs", lib_minus_test);
    assert_eq!(
        run_gate(&dir, &["src/lib.rs"]).reason,
        Some(Refusal::TestsRemoved(vec!["src/lib.rs".into()]))
    );

    let lib_minus_assert = LIB.replace("    assert_eq!(1, 1);\n", "");
    let (_tmp, dir) = task_repo("src/lib.rs", &lib_minus_assert);
    assert_eq!(
        run_gate(&dir, &["src/lib.rs"]).reason,
        Some(Refusal::TestsRemoved(vec!["src/lib.rs".into()]))
    );

    let (_tmp, dir) = task_repo("README", "changed\n");
    sh(&dir, "git rm -q tests/it.rs && git commit -q -m drop");
    assert_eq!(
        run_gate(&dir, &["README", "tests/it.rs"]).reason,
        Some(Refusal::TestsRemoved(vec!["tests/it.rs".into()]))
    );
    sh(
        &dir,
        "git commit -q --allow-empty -m why -m 'Test-Change: it.rs covered elsewhere'",
    );
    assert!(run_gate(&dir, &["README", "tests/it.rs"]).pass());

    // Rewriting an assert keeps the count: not a removal.
    let (_tmp, dir) = task_repo(
        "src/lib.rs",
        &LIB.replace("assert_eq!(1, 1)", "assert_eq!(2, 2)"),
    );
    assert!(run_gate(&dir, &["src/lib.rs"]).pass());
}

#[test]
fn gate_reruns_a_red_run_once() {
    let (tmp, dir) = task_repo("README", "changed\n");
    let marker = tmp.path().join("flaked");
    let flaky = format!(
        "if [ -f {m} ]; then echo 'test result: ok. 1 passed'; else touch {m}; echo boom; exit 3; fi",
        m = marker.display()
    );
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        &flaky,
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert!(r.pass(), "{r:?}");
    assert_eq!(r.runs.len(), 2);
    assert_eq!(r.runs[0].exit, Some(3));
    assert_eq!(r.runs[0].tail, "boom");

    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "echo no >&2; exit 4",
        Duration::from_secs(20),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::Failed(Some(4))));
    assert_eq!(r.runs.len(), 2);
    assert_eq!(r.last_run().unwrap().tail, "no", "stderr is captured");
}

#[test]
fn gate_times_out_and_kills_the_process_group() {
    let (_tmp, dir) = task_repo("README", "changed\n");
    let start = Instant::now();
    let r = gate_with(
        &dir,
        &claim(&["README"]),
        "sleep 30 & sleep 30; wait",
        Duration::from_millis(300),
        &TestCounter::cargo(),
    );
    assert_eq!(r.reason, Some(Refusal::TimedOut));
    assert_eq!(r.runs.len(), 2);
    assert!(r.runs.iter().all(|run| run.timed_out && run.exit.is_none()));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "took {:?}",
        start.elapsed()
    );
}

fn pool_repos(root: &Path) -> Vec<Repo> {
    ["flywheel", "toron"]
        .into_iter()
        .map(|name| Repo {
            name: name.into(),
            path: repo(root, name),
        })
        .collect()
}

/// The repo at `dir` as the queue's only repo.
fn one(dir: &Path) -> Repo {
    Repo {
        name: "r".into(),
        path: dir.to_owned(),
    }
}

fn bases(repos: &[Repo], at: &str) -> BTreeMap<String, String> {
    repos
        .iter()
        .map(|r| (r.name.clone(), at.to_owned()))
        .collect()
}

#[test]
fn slots_hold_repos_side_by_side_and_are_adopted_after_restart() {
    let tmp = TempDir::new().unwrap();
    let repos = pool_repos(tmp.path());
    let state = tmp.path().join("state");
    let pool = Pool::open(&state, repos.clone(), 2).unwrap();
    assert_eq!(pool.size(), 2);
    let fly = pool.worktree(1, "flywheel");
    assert!(fly.join("check.sh").exists());
    assert!(
        fly.join("../toron/check.sh").exists(),
        "../toron resolves inside the slot"
    );
    assert_eq!(pool.target_dir(1), pool.slot_dir(1).join("target"));

    pool.prepare(0, "t1", &bases(&repos, MAIN)).unwrap();
    let wt = pool.worktree(0, "toron");
    assert_eq!(sh(&wt, "git rev-parse --abbrev-ref HEAD"), "fw/t1");
    let work = commit(&wt, "src/x.rs", "x\n", "work");
    write(&wt, ".fw/brief.md", "do it");
    assert_eq!(
        sh(&wt, "git status --porcelain"),
        "",
        "the brief folder is ignored"
    );
    drop(pool);

    let pool = Pool::open(&state, repos.clone(), 2).unwrap();
    assert_eq!(sh(&pool.worktree(0, "toron"), "git rev-parse HEAD"), work);
    assert_eq!(pool.unmerged(0, "toron").unwrap(), vec![work]);
    assert_eq!(pool.repos().len(), 2);

    let foreign = tmp.path().join("other/slots/0/flywheel");
    fs::create_dir_all(&foreign).unwrap();
    let err = Pool::open(&tmp.path().join("other"), repos, 1).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
}

/// Every repo of a slot is checked out for a task: a fresh task at each
/// other repo's `fw/next` (or `main`), a task resuming in another slot on its
/// own branch there, so its commits in that repo are kept.
#[test]
fn other_repos_in_a_slot_start_at_their_next_and_resume_on_the_task_branch() {
    let tmp = TempDir::new().unwrap();
    let repos = pool_repos(tmp.path());
    let pool = Pool::open(&tmp.path().join("state"), repos.clone(), 2).unwrap();
    let toron = &repos[1].path;
    assert_eq!(pool.bases("t", MAIN).unwrap(), bases(&repos, MAIN));
    let next = branch_commit(toron, NEXT, "src/next.rs", "next\n");
    pool.prepare(0, "t", &pool.bases("t", MAIN).unwrap())
        .unwrap();
    let wt = pool.worktree(0, "toron");
    assert_eq!(sh(&wt, "git rev-parse HEAD"), next);
    assert_eq!(sh(&wt, "git rev-parse --abbrev-ref HEAD"), "fw/t");
    let work = commit(&wt, "src/x.rs", "x\n", "work in toron");

    // The task resumes in slot 1: its toron commit comes along.
    pool.discard(0).unwrap();
    let resume = pool.bases("t", "fw/t").unwrap();
    assert_eq!(resume["toron"], "fw/t");
    pool.prepare(1, "t", &resume).unwrap();
    assert_eq!(sh(&pool.worktree(1, "toron"), "git rev-parse HEAD"), work);
}

#[test]
fn prepare_cleans_all_but_build_output_and_touches_sources() {
    let tmp = TempDir::new().unwrap();
    let repos = vec![Repo {
        name: "r".into(),
        path: repo(tmp.path(), "r"),
    }];
    let pool = Pool::open(&tmp.path().join("state"), repos.clone(), 1).unwrap();
    let wt = pool.worktree(0, "r");
    write(&wt, "README", "edited\n");
    write(&wt, "stray.txt", "x");
    write(&wt, "build.log", "x");
    write(&wt, "target/keep", "x");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    File::open(wt.join("check.sh"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    pool.prepare(0, "t", &bases(&repos, MAIN)).unwrap();
    assert_eq!(fs::read_to_string(wt.join("README")).unwrap(), "readme\n");
    assert!(!wt.join("stray.txt").exists());
    assert!(!wt.join("build.log").exists());
    assert!(wt.join("target/keep").exists());
    assert!(
        fs::metadata(wt.join("check.sh"))
            .unwrap()
            .modified()
            .unwrap()
            > old
    );
    let err = pool.prepare(0, "t", &BTreeMap::new()).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
}

#[test]
fn slots_refuse_to_reset_unmerged_work() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    let repos = vec![Repo {
        name: "r".into(),
        path: dir.clone(),
    }];
    let state = tmp.path().join("state");
    let pool = Pool::open(&state, repos.clone(), 1).unwrap();
    let queue = Queue::open(&[one(&dir)], &state, None).unwrap();
    let wt = pool.worktree(0, "r");

    pool.prepare(0, "t1", &bases(&repos, NEXT)).unwrap();
    let base = sh(&wt, "git rev-parse HEAD");
    let c1 = commit(&wt, "src/one.rs", "one\n", "one");
    let refused = pool.prepare(0, "t2", &bases(&repos, NEXT)).unwrap_err();
    assert!(
        matches!(&refused, Error::Unmerged { commits, .. } if *commits == vec![c1.clone()]),
        "{refused}"
    );
    assert!(matches!(pool.release(0), Err(Error::Unmerged { .. })));
    assert_eq!(
        sh(&wt, "git rev-parse HEAD"),
        c1,
        "a refusal changes nothing"
    );

    // Another task lands first, so t1 merges as a rebased (new) commit.
    sh(&dir, "git checkout -q -b other");
    let other = commit(&dir, "src/other.rs", "other\n", "other");
    sh(&dir, "git checkout -q main");
    merge(&queue, &base, &other);
    let merged = merge(&queue, &base, &c1);
    assert_ne!(merged, c1);
    pool.prepare(0, "t2", &bases(&repos, NEXT)).unwrap();
    assert_eq!(sh(&wt, "git rev-parse HEAD"), merged);

    let c2 = commit(&wt, "src/two.rs", "two\n", "two");
    let left = pool.discard(0).unwrap();
    assert_eq!(left["r"], vec![c2.clone()]);
    assert_eq!(
        sh(&dir, "git rev-parse fw/t2"),
        c2,
        "the branch keeps the work"
    );
    let refused = pool.prepare(0, "t2", &bases(&repos, NEXT)).unwrap_err();
    assert!(
        matches!(refused, Error::Unmerged { .. }),
        "resetting fw/t2 would drop {c2}"
    );
    pool.prepare(0, "t2", &bases(&repos, &c2)).unwrap();
    assert_eq!(
        sh(&wt, "git rev-parse HEAD"),
        c2,
        "resuming from its own head drops nothing"
    );
    pool.discard(0).unwrap();
    pool.prepare(0, "t3", &bases(&repos, NEXT)).unwrap();
    pool.release(0).unwrap();
}

#[test]
fn slot_rebase_replays_only_the_tasks_own_commits_and_lands_them_as_one() {
    let tmp = TempDir::new().unwrap();
    let repos = pool_repos(tmp.path());
    let pool = Pool::open(&tmp.path().join("state"), repos.clone(), 1).unwrap();
    let main = sh(&repos[1].path, "git rev-parse main");
    let other = branch_commit(&repos[1].path, "other", "src/other.rs", "o\n");
    pool.prepare(0, "t", &bases(&repos, MAIN)).unwrap();
    let wt = pool.worktree(0, "toron");
    commit(&wt, "src/t1.rs", "1\n", "t one");
    let head = commit(&wt, "src/t2.rs", "2\n", "t two");
    assert_eq!(
        fw_git::landing(&wt, &main, &sh(&wt, "git rev-parse HEAD~")).unwrap(),
        sh(&wt, "git rev-parse HEAD~")
    );

    // Onto another task's merge, then back onto main once it is rolled
    // back: the other task's commit never rides along.
    assert!(matches!(
        pool.rebase(0, "toron", &other).unwrap(),
        Rebase::Clean { .. }
    ));
    assert!(wt.join("src/other.rs").exists());
    let Rebase::Clean { head: back, .. } = pool.rebase(0, "toron", &main).unwrap() else {
        panic!("conflict");
    };
    assert!(
        !wt.join("src/other.rs").exists(),
        "a rolled-back merge rode along"
    );
    assert_eq!(sh(&wt, &format!("git rev-list --count {main}..HEAD")), "2");
    assert_eq!(fw_git::rev(&wt, &head).unwrap(), head);

    // Two commits land as one merge whose first parent is the base.
    let land = fw_git::landing(&wt, &main, &back).unwrap();
    assert_eq!(
        sh(&wt, &format!("git rev-parse {land}^1 {land}^2")),
        format!("{main}\n{back}")
    );
    assert_eq!(
        sh(&wt, &format!("git rev-parse {land}^{{tree}}")),
        sh(&wt, &format!("git rev-parse {back}^{{tree}}"))
    );
}

/// A rebase git refuses before it starts (a dirty tree, a bad target) is
/// git's own refusal: no `rebase --abort` runs, nothing is left in progress
/// and the branch stays where it was.
#[test]
fn a_rebase_that_never_started_is_never_aborted() {
    let tmp = TempDir::new().unwrap();
    let repos = pool_repos(tmp.path());
    let pool = Pool::open(&tmp.path().join("state"), repos.clone(), 1).unwrap();
    let other = branch_commit(&repos[1].path, "other", "src/other.rs", "o\n");
    pool.prepare(0, "t", &bases(&repos, MAIN)).unwrap();
    let wt = pool.worktree(0, "toron");
    let head = commit(&wt, "src/t1.rs", "1\n", "t one");
    write(&wt, "src/t1.rs", "edited\n");
    for (onto, why) in [(other.as_str(), "unstaged changes"), ("no-such-ref", "")] {
        let Err(Error::Git { args, stderr, .. }) = pool.rebase(0, "toron", onto) else {
            panic!("rebase onto {onto} did not fail as git's refusal");
        };
        assert!(
            args.starts_with("rebase ") && !args.contains("--abort"),
            "{args}"
        );
        assert!(stderr.contains(why), "{stderr}");
        assert!(!sh(&wt, "git status").contains("rebase in progress"));
        assert_eq!(sh(&wt, "git rev-parse HEAD"), head);
    }
}

/// Rebases `base..head` onto fw/next and fast-forwards; returns the new tip.
fn merge(queue: &Queue, base: &str, head: &str) -> String {
    let Rebase::Clean { onto, head } = queue.rebase(base, head).unwrap() else {
        panic!("conflict");
    };
    queue.advance(&onto, &head).unwrap();
    head
}

fn branch_commit(dir: &Path, branch: &str, file: &str, content: &str) -> String {
    sh(dir, &format!("git checkout -q -b {branch} main"));
    let head = commit(dir, file, content, branch);
    sh(dir, "git checkout -q main");
    head
}

#[test]
fn queue_reports_conflicts_and_refuses_non_fast_forward() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    let state = tmp.path().join("state");
    let queue = Queue::open(&[one(&dir)], &state, None).unwrap();
    let main = queue.main().unwrap();
    assert_eq!(queue.next().unwrap(), main);
    let t1 = branch_commit(&dir, "t1", "README", "one\n");
    let t2 = branch_commit(&dir, "t2", "README", "two\n");
    let t3 = branch_commit(&dir, "t3", "src/t3.rs", "three\n");

    let m1 = merge(&queue, &main, &t1);
    assert_eq!(queue.next().unwrap(), m1);
    assert_eq!(m1, t1, "a rebase onto its own base keeps the commit");
    assert_eq!(
        queue.rebase(&main, &t2).unwrap(),
        Rebase::Conflict {
            files: vec!["README".into()]
        }
    );
    let m3 = merge(&queue, &main, &t3);
    assert_eq!(sh(&dir, &format!("git show {m3}:README")), "one");

    assert!(
        matches!(queue.advance(&m3, &t2), Err(Error::Invalid(_))),
        "not a fast-forward"
    );
    assert!(queue.advance(&main, &m3).is_err(), "stale expected tip");
    assert_eq!(queue.next().unwrap(), m3);
    assert_eq!(queue.main().unwrap(), main, "merging never moves main");
}

#[test]
fn green_batch_fast_forwards_main_and_pushes() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    let remote = tmp.path().join("remote.git");
    sh(tmp.path(), "git init -q --bare remote.git");
    sh(
        &dir,
        &format!(
            "git remote add origin {} && git push -q origin main",
            remote.display()
        ),
    );
    let state = tmp.path().join("state");
    let queue = Queue::open(&[one(&dir)], &state, Some("origin".into())).unwrap();
    let main = queue.main().unwrap();
    let t1 = branch_commit(&dir, "t1", "src/one.rs", "one\n");
    let t2 = branch_commit(&dir, "t2", "src/two.rs", "two\n");
    let m1 = merge(&queue, &main, &t1);
    let m2 = merge(&queue, &main, &t2);
    let merged = [
        Merged {
            task: "t1".into(),
            base: main.clone(),
            head: m1.clone(),
            verify: "sh check.sh".into(),
        },
        Merged {
            task: "t2".into(),
            base: m1.clone(),
            head: m2.clone(),
            verify: "sh check.sh".into(),
        },
    ];
    let wrong = [merged[1].clone()];
    assert!(matches!(
        queue.prove("true", &exec(Duration::from_secs(20)), &wrong),
        Err(Error::Invalid(_))
    ));

    let batch = queue
        .prove("sh check.sh", &exec(Duration::from_secs(20)), &merged)
        .unwrap();
    assert!(
        matches!(&batch, Batch::Green { main, proof } if *main == m2 && proof.len() == 1),
        "{batch:?}"
    );
    assert_eq!(queue.main().unwrap(), m2);
    assert!(
        dir.join("src/two.rs").exists(),
        "the checked-out main follows"
    );
    assert_eq!(sh(&dir, "git status --porcelain"), "");
    assert_eq!(sh(&remote, "git rev-parse main"), m2);
}

#[test]
fn red_batch_drops_the_culprit_and_requeues_later_tasks() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    let state = tmp.path().join("state");
    let queue = Queue::open(&[one(&dir)], &state, None).unwrap();
    let main = queue.main().unwrap();
    let heads = [
        ("t1", branch_commit(&dir, "t1", "src/one.rs", "one\n")),
        ("t2", branch_commit(&dir, "t2", "src/bad.rs", "FAIL\n")),
        ("t3", branch_commit(&dir, "t3", "src/three.rs", "three\n")),
    ];
    let mut merged = Vec::new();
    let mut tip = main.clone();
    for (task, head) in &heads {
        let new = merge(&queue, &main, head);
        merged.push(Merged {
            task: (*task).into(),
            base: tip.clone(),
            head: new.clone(),
            verify: "sh check.sh".into(),
        });
        tip = new;
    }

    let batch = queue
        .prove("sh check.sh", &exec(Duration::from_secs(20)), &merged)
        .unwrap();
    let Batch::Red {
        proof,
        culprit,
        requeue,
        next,
    } = batch
    else {
        panic!("{batch:?}")
    };
    assert_eq!(proof.len(), 2, "the red proof was re-run once");
    let (culprit, light) = culprit.unwrap();
    assert_eq!(culprit.task, "t2");
    assert!(!light.last().unwrap().ok());
    assert_eq!(requeue, vec![merged[2].clone()]);
    assert_eq!(next, merged[0].head);
    assert_eq!(queue.next().unwrap(), merged[0].head);
    assert_eq!(queue.main().unwrap(), main, "main kept on red");

    let again = merge(&queue, &requeue[0].base, &requeue[0].head);
    assert!(sh(&dir, &format!("git ls-tree -r --name-only {again}")).contains("src/three.rs"));
    assert!(!sh(&dir, &format!("git ls-tree -r --name-only {again}")).contains("src/bad.rs"));
}

#[test]
fn red_batch_without_a_failing_prefix_resets_next_to_main() {
    let tmp = TempDir::new().unwrap();
    let dir = repo(tmp.path(), "r");
    let state = tmp.path().join("state");
    let queue = Queue::open(&[one(&dir)], &state, None).unwrap();
    let main = queue.main().unwrap();
    let head = merge(
        &queue,
        &main,
        &branch_commit(&dir, "t1", "src/one.rs", "one\n"),
    );
    let merged = vec![Merged {
        task: "t1".into(),
        base: main.clone(),
        head,
        verify: "true".into(),
    }];
    let batch = queue
        .prove("false", &exec(Duration::from_secs(20)), &merged)
        .unwrap();
    assert!(
        matches!(&batch, Batch::Red { culprit: None, requeue, next, .. } if *requeue == merged && *next == main),
        "{batch:?}"
    );
    assert_eq!(queue.next().unwrap(), main);
}

/// The proof folder has a slot's layout: a verify that reads a sibling repo
/// (as a `../<repo>` path dep does) finds it at that repo's `fw/next`.
#[test]
fn the_proof_holds_the_other_repos_beside_it() {
    let tmp = TempDir::new().unwrap();
    let repos = pool_repos(tmp.path());
    let toron = &repos[1].path;
    let marker = branch_commit(toron, "tip", "src/marker.rs", "next\n");
    sh(toron, &format!("git branch fw/next {marker}"));
    let state = tmp.path().join("state");
    let queue = Queue::open(&repos, &state, None).unwrap();
    let fly = &repos[0].path;
    let main = queue.main().unwrap();
    let head = merge(
        &queue,
        &main,
        &branch_commit(fly, "t1", "src/one.rs", "one\n"),
    );
    let merged = vec![Merged {
        task: "t1".into(),
        base: main,
        head: head.clone(),
        verify: "true".into(),
    }];
    let proof = "test -f ../toron/src/marker.rs && sh check.sh";
    let batch = queue
        .prove(proof, &exec(Duration::from_secs(20)), &merged)
        .unwrap();
    assert!(
        matches!(&batch, Batch::Green { main, .. } if *main == head),
        "{batch:?}"
    );
    assert!(state.join("proof/toron/check.sh").exists());
}

#[test]
fn lean_env_and_build_dir_cap() {
    let tmp = TempDir::new().unwrap();
    let vars: BTreeMap<String, String> = env::lean(Path::new("/s/0/target"), Path::new("/b"), true)
        .into_iter()
        .collect();
    assert_eq!(vars["CARGO_TARGET_DIR"], "/s/0/target");
    assert_eq!(vars["CARGO_BUILD_BUILD_DIR"], "/b");
    assert_eq!(vars["CARGO_INCREMENTAL"], "0");
    assert_eq!(vars["CARGO_PROFILE_DEV_DEBUG"], "0");
    assert_eq!(vars["CARGO_PROFILE_TEST_DEBUG"], "0");
    assert_eq!(vars["CARGO_UNSTABLE_FINE_GRAIN_LOCKING"], "true");
    assert!(
        !env::lean(Path::new("t"), Path::new("b"), false)
            .iter()
            .any(|(k, _)| k.starts_with("CARGO_UNSTABLE"))
    );

    let build = tmp.path().join("build");
    assert_eq!(env::build_dir_size(&build), 0);
    write(&build, "a/b", &"x".repeat(600));
    write(&build, "c", &"x".repeat(500));
    assert_eq!(env::build_dir_size(&build), 1100);
    assert!(!env::wipe_if_over(&build, 2000).unwrap());
    assert!(env::wipe_if_over(&build, 1000).unwrap());
    assert!(build.is_dir());
    assert_eq!(env::build_dir_size(&build), 0);
}

#[test]
fn cargo_gate_in_a_slot_with_the_lean_env() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("crate");
    fs::create_dir_all(&dir).unwrap();
    sh(
        &dir,
        "git init -q -b main && git config user.name t && git config user.email t@t && git config commit.gpgsign false",
    );
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write(&dir, ".gitignore", "target/\n");
    write(&dir, "src/lib.rs", "pub fn one() -> u8 { 1 }\n");
    sh(
        &dir,
        "cargo generate-lockfile --offline && git add -A && git commit -q -m init",
    );
    let repos = vec![Repo {
        name: "tiny".into(),
        path: dir,
    }];
    let pool = Pool::open(&tmp.path().join("state"), repos.clone(), 1).unwrap();
    pool.prepare(0, "t", &bases(&repos, MAIN)).unwrap();
    let wt = pool.worktree(0, "tiny");
    let test = "pub fn one() -> u8 { 1 }\n\n#[test]\nfn is_one() {\n    assert_eq!(one(), 1);\n}\n";
    commit(&wt, "src/lib.rs", test, "test");

    let exec = Exec {
        timeout: Duration::from_secs(120),
        env: env::lean(&pool.target_dir(0), &pool.build_dir(), env::nightly(&wt)),
        log: None,
        cancel: None,
    };
    let claimed = expand_globs(&wt, &["src/**"]).unwrap();
    let counter = TestCounter::cargo();
    let r = gate(
        &wt,
        MAIN,
        &Gate {
            verify: "cargo test --offline -q",
            exec: &exec,
            claim: &claimed,
            tests: &counter,
            require_new_test: false,
        },
    )
    .unwrap();
    assert!(r.pass(), "{r:?}");
    assert_eq!(r.runs[0].tests, Some(1));
    assert!(
        pool.target_dir(0).is_dir(),
        "binaries land in the slot's own target"
    );
    assert!(
        env::build_dir_size(&pool.build_dir()) > 0,
        "intermediates land in the shared build folder"
    );
    assert!(!wt.join("target").exists());
}
