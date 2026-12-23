//! Real processes, panes and hooks. This binary is its own `fw`: started
//! with `FAKE_FW_STATE` set it answers `done`, `need`, `hook`,
//! `relay-harness` and `stub-harness` the way the conductor will, with the
//! real turn-end decision. Without it, it runs the tests below in order.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use fw_proc::brief::FIRST_PROMPT;
use fw_proc::exec::{ExecEvent, pid_alive, stop, supervise};
use fw_proc::harness::{Claude, Failure, Harness, Launch, Relay, Stub};
use fw_proc::hook::{Decision, HookCall, HookEvent, NUDGE};
use fw_proc::pane::{Headless, PaneBackend, PaneRef, PaneStatus, Rex, Tmux};
use fw_proc::relay::{self, Next};
use fw_proc::stub::{self, Script};

const STATE: &str = "FAKE_FW_STATE";
const SECS: Duration = Duration::from_secs(10);

fn main() {
    if let Ok(state) = env::var(STATE) {
        std::process::exit(fake_fw(
            Path::new(&state),
            &env::args().skip(1).collect::<Vec<_>>(),
        ));
    }
    let tmux_dir = tempfile::tempdir().unwrap();
    // SAFETY: still single-threaded; every tmux call below uses a private server.
    unsafe {
        env::set_var("TMUX_TMPDIR", tmux_dir.path());
        env::remove_var("TMUX");
    }
    let filter = env::args().skip(1).find(|a| !a.starts_with('-'));
    let tests: [(&str, fn()); 7] = [
        ("tmux_panes", tmux_panes),
        ("rex_panes", rex_panes),
        ("headless_pane", headless_pane),
        ("exec_stops_the_whole_group", exec_stops_the_whole_group),
        ("exec_forwards_signals", exec_forwards_signals),
        ("relay_round_trip", relay_round_trip),
        ("stub_script", stub_script),
    ];
    let start = Instant::now();
    let mut ran = 0;
    for (name, test) in tests {
        if filter.as_deref().is_none_or(|f| name.contains(f)) {
            let t = Instant::now();
            test();
            println!("test {name} ... ok ({:.2}s)", t.elapsed().as_secs_f64());
            ran += 1;
        }
    }
    let _ = Command::new("tmux").arg("kill-server").output();
    println!(
        "\ntest result: ok. {ran} passed; finished in {:.2}s",
        start.elapsed().as_secs_f64()
    );
}

fn fake_fw(state: &Path, args: &[String]) -> i32 {
    let me = vec![env::current_exe().unwrap().to_string_lossy().into_owned()];
    log(state, &args.join(" "));
    match args[0].as_str() {
        "done" | "need" => {
            fs::write(state.join("settled"), args[1..].join(" ")).unwrap();
            0
        }
        "hook" => {
            let mut stdin = String::new();
            io::stdin().read_to_string(&mut stdin).unwrap();
            let call = HookCall::parse(&args[1..], &stdin).unwrap();
            if call.event != HookEvent::TurnEnd {
                let failure = Claude { bin: String::new() }.classify_failure(None, Some(&call));
                log(state, &format!("failure {failure:?}"));
                println!("{{}}");
                return 0;
            }
            log(state, &format!("calls {}", call.payload["calls"]));
            let blocks: u32 = read(state, "blocks").trim().parse().unwrap_or(0);
            let settled = fs::remove_file(state.join("settled")).is_ok();
            let queued: Vec<String> = read(state, "queue").lines().map(str::to_string).collect();
            let _ = fs::remove_file(state.join("queue"));
            let decision = Decision::decide(blocks, settled, &queued);
            if matches!(decision, Decision::Block { .. }) {
                fs::write(state.join("blocks"), (blocks + 1).to_string()).unwrap();
            }
            log(state, &format!("decision {decision:?}"));
            println!("{}", decision.to_json());
            0
        }
        "relay-harness" => {
            let (session, prompt) = (&args[2], &args[4]);
            let dir = state.join("relay").join(session);
            relay::run_harness(&dir, session, prompt, &me, &mut io::stdout()).unwrap()
        }
        "stub-harness" => {
            let script: Script =
                serde_json::from_str(&fs::read_to_string(&args[4]).unwrap()).unwrap();
            let pos = state.join(format!("{}.pos", args[2]));
            let cwd = env::current_dir().unwrap();
            stub::run(
                &script,
                &args[2],
                &args[6],
                &me,
                &cwd,
                &pos,
                &mut io::stdout(),
            )
            .unwrap()
        }
        other => panic!("fake fw: unknown verb {other}"),
    }
}

fn read(state: &Path, name: &str) -> String {
    fs::read_to_string(state.join(name)).unwrap_or_default()
}

fn log(state: &Path, line: &str) {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join("log"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + SECS;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn s(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}

fn fake_env(state: &Path) -> Vec<(String, String)> {
    vec![(STATE.to_string(), state.to_string_lossy().into_owned())]
}

fn exe() -> PathBuf {
    env::current_exe().unwrap()
}

/// Gone, or a zombie nobody reaps (a container's pid 1 may not).
fn dead(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(") ")
            .next()
            .is_some_and(|rest| rest.starts_with('Z')),
        Err(_) => true,
    }
}

/// The pane stays, as exited. tmux now and then marks a pane dead without
/// its exit status (about 1 run in 50 here); `fw exec` reports the code.
fn assert_exits(tmux: &Tmux, pane: &PaneRef, code: i32) {
    wait_for("the pane's program to end", || !tmux.alive(pane).unwrap());
    let status = tmux.status(pane).unwrap();
    assert!(
        matches!(status, PaneStatus::Exited { code: c } if c.is_none_or(|c| c == code)),
        "{status:?}"
    );
}

fn tmux_panes() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let tmux = Tmux::for_state_dir(cwd);
    let script = r#"printf '%s %s' "$FOO" "$1" > out; exec sleep 30"#;
    let env = [("FOO".to_string(), "bar baz".to_string())];
    let crew = tmux
        .open(
            "slot-1",
            cwd,
            &s(&["sh", "-c", script, "sh", "semi;"]),
            &env,
        )
        .unwrap();
    wait_for("the crew's output", || cwd.join("out").exists());
    wait_for("the output to be written", || {
        fs::read_to_string(cwd.join("out")).unwrap() == "bar baz semi;"
    });
    assert!(matches!(
        tmux.status(&crew).unwrap(),
        PaneStatus::Running { pid: Some(_) }
    ));
    tmux.focus(&crew).unwrap();

    // remain-on-exit: a program that ends at once stays readable with its code.
    let quick = tmux
        .open("slot-2", cwd, &s(&["sh", "-c", "exit 3"]), &[])
        .unwrap();
    assert_exits(&tmux, &quick, 3);
    assert!(!tmux.alive(&quick).unwrap());

    // Re-adopt after the backend value is dropped, as after a conductor restart.
    let stored = serde_json::to_string(&crew).unwrap();
    drop(tmux);
    let tmux = Tmux::for_state_dir(cwd);
    let crew: PaneRef = serde_json::from_str(&stored).unwrap();
    assert!(tmux.alive(&crew).unwrap());

    // The slot's next crew replaces the finished one.
    let next = tmux.open("slot-2", cwd, &s(&["sleep", "30"]), &[]).unwrap();
    assert_ne!(next, quick);
    assert_eq!(tmux.status(&quick).unwrap(), PaneStatus::Gone);

    for pane in [&crew, &next] {
        tmux.close(pane).unwrap();
        assert_eq!(tmux.status(pane).unwrap(), PaneStatus::Gone);
    }
    tmux.close(&crew).unwrap();
    let other = Tmux {
        session: "other".into(),
    };
    assert!(other.status(&crew).is_err());
}

/// The `rex` on PATH when its server answers. With `REQUIRE_REX=1` a
/// missing rex fails the test; otherwise it is skipped with a line.
fn rex_bin() -> Option<PathBuf> {
    let bin = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("rex"))
        .find(|p| p.is_file());
    let up = bin.as_ref().is_some_and(|b| {
        Command::new(b)
            .args(["--autostart=false", "server", "status"])
            .output()
            .is_ok_and(|o| o.status.success())
    });
    if up {
        return bin;
    }
    let why = if bin.is_some() {
        "its server does not answer"
    } else {
        "no rex on PATH"
    };
    assert!(
        env::var("REQUIRE_REX").as_deref() != Ok("1"),
        "REQUIRE_REX=1 but {why}"
    );
    println!("rex_panes: skipped ({why})");
    None
}

/// Kills the test's rex session however the test ends.
struct RexSession(PathBuf, String);

impl Drop for RexSession {
    fn drop(&mut self) {
        let _ = Command::new(&self.0).args(["kill", &self.1]).output();
    }
}

fn rex_panes() {
    let Some(bin) = rex_bin() else { return };
    let session = format!("fw-test-{}", std::process::id());
    let _cleanup = RexSession(bin.clone(), session.clone());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let rex = Rex {
        bin: bin.clone(),
        session: session.clone(),
    };
    // The first open creates the session; the crew is its first block.
    let script = r#"printf '%s|%s|%s' "$FOO" "$PWD" "$1" > out; sleep 2; exit 7"#;
    let env = [("FOO".to_string(), "bar baz".to_string())];
    let crew = rex
        .open(
            "slot-1",
            cwd,
            &s(&["bash", "-c", script, "bash", "semi;$HOME"]),
            &env,
        )
        .unwrap();
    wait_for("the crew's output", || cwd.join("out").exists());
    let want = format!("bar baz|{}|semi;$HOME", cwd.display());
    wait_for("the output to be written", || {
        fs::read_to_string(cwd.join("out")).unwrap() == want
    });
    assert!(
        matches!(
            rex.status(&crew).unwrap(),
            PaneStatus::Running { pid: Some(_) }
        ),
        "a sleeping bash -c script runs"
    );
    rex.focus(&crew).unwrap();

    // A second open adds a block to the session, labelled.
    let next = rex.open("slot-2", cwd, &s(&["sleep", "30"]), &[]).unwrap();
    assert!(rex.alive(&next).unwrap());
    rex.focus(&next).unwrap();
    let list = Command::new(&bin)
        .args(["block", "ls", "-s", &session, "--json"])
        .output()
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let labels: Vec<&str> = list["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["label"].as_str())
        .collect();
    assert_eq!(labels, ["slot-1", "slot-2"]);

    // --keep-open: the finished crew stays readable with its code.
    wait_for("the crew to end", || !rex.alive(&crew).unwrap());
    assert_eq!(
        rex.status(&crew).unwrap(),
        PaneStatus::Exited { code: Some(7) }
    );
    rex.focus(&crew).unwrap();

    // Re-adopt after the backend value is dropped, as after a conductor restart.
    let stored = serde_json::to_string(&[&crew, &next]).unwrap();
    drop(rex);
    let rex = Rex {
        bin,
        session: session.clone(),
    };
    let [crew, next]: [PaneRef; 2] = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        rex.status(&crew).unwrap(),
        PaneStatus::Exited { code: Some(7) }
    );
    assert!(rex.alive(&next).unwrap());

    // A slot's next launch closes its finished block, never a live one.
    let again = rex.open("slot-1", cwd, &s(&["sleep", "30"]), &[]).unwrap();
    assert_eq!(rex.status(&crew).unwrap(), PaneStatus::Gone);
    let beside = rex.open("slot-2", cwd, &s(&["sleep", "30"]), &[]).unwrap();
    assert!(rex.alive(&next).unwrap() && rex.alive(&beside).unwrap());

    for pane in [&crew, &next, &again, &beside] {
        rex.close(pane).unwrap();
        assert_eq!(rex.status(pane).unwrap(), PaneStatus::Gone);
        rex.close(pane).unwrap();
        assert!(rex.focus(pane).is_err());
    }
    let other = Rex {
        bin: rex.bin.clone(),
        session: "other".into(),
    };
    assert!(other.status(&crew).is_err());
}

fn headless_pane() {
    let dir = tempfile::tempdir().unwrap();
    let headless = Headless::new(dir.path().join("logs"));
    let argv = s(&["sh", "-c", "echo $FOO; exit 4"]);
    let env = [("FOO".to_string(), "hi".to_string())];
    let quick = headless.open("a", dir.path(), &argv, &env).unwrap();
    wait_for("exit 4", || {
        headless.status(&quick).unwrap() == PaneStatus::Exited { code: Some(4) }
    });
    assert_eq!(
        fs::read_to_string(dir.path().join("logs/a.log")).unwrap(),
        "hi\n"
    );
    let slow = headless
        .open("b", dir.path(), &s(&["sleep", "30"]), &[])
        .unwrap();
    assert!(headless.alive(&slow).unwrap());
    headless.close(&slow).unwrap();
    assert!(!headless.alive(&slow).unwrap());
}

/// Run `argv` under the supervisor on a thread; returns the pid and the
/// thread that yields the exit event, plus the reports channel.
fn supervised(
    argv: Vec<String>,
) -> (
    u32,
    thread::JoinHandle<ExecEvent>,
    mpsc::Receiver<ExecEvent>,
) {
    let (tx, rx) = mpsc::channel();
    let handle =
        thread::spawn(move || supervise(&argv, None, &[], |e| tx.send(e).unwrap()).unwrap());
    let ExecEvent::Started { pid } = rx.recv_timeout(SECS).unwrap() else {
        panic!("no start")
    };
    (pid, handle, rx)
}

fn exec_stops_the_whole_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("grandchild");
    let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let (pid, handle, rx) = supervised(s(&["sh", "-c", &script]));
    wait_for("the grandchild", || {
        fs::read_to_string(&pidfile).is_ok_and(|p| p.ends_with('\n'))
    });
    let grandchild: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(grandchild));
    stop(pid, Duration::from_secs(2)).unwrap();
    let exited = handle.join().unwrap();
    assert_eq!(
        exited,
        ExecEvent::Exited {
            code: None,
            signal: Some(libc::SIGTERM)
        }
    );
    assert_eq!(rx.recv().unwrap(), exited);
    wait_for("the grandchild to die", || dead(grandchild));

    // A group that ignores SIGTERM gets SIGKILL after the grace period.
    let (pid, handle, _rx) = supervised(s(&["sh", "-c", "trap '' TERM; sleep 30"]));
    thread::sleep(Duration::from_millis(100));
    stop(pid, Duration::from_millis(300)).unwrap();
    assert_eq!(
        handle.join().unwrap(),
        ExecEvent::Exited {
            code: None,
            signal: Some(libc::SIGKILL)
        }
    );
    stop(pid, Duration::from_millis(10)).unwrap();
}

fn exec_forwards_signals() {
    let (_pid, handle, _rx) = supervised(s(&["sleep", "30"]));
    // SAFETY: the supervisor's handler forwards the signal to the child group.
    unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
    assert_eq!(
        handle.join().unwrap(),
        ExecEvent::Exited {
            code: None,
            signal: Some(libc::SIGINT)
        }
    );
}

fn relay_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let (state, slot) = (dir.path(), dir.path().join("slot"));
    fs::create_dir(&slot).unwrap();
    let relay_dir = state.join("relay/s1");
    let harness = Relay { fw_bin: exe() };
    let tmux = Tmux {
        session: "fw-relay".into(),
    };
    let mut launch = Launch {
        session: "s1",
        model: None,
        resume: false,
        first_prompt: FIRST_PROMPT,
        edits_off: false,
    };
    let pane = tmux
        .open(
            "slot-1",
            &slot,
            &harness.launch_argv(&launch),
            &fake_env(state),
        )
        .unwrap();

    assert_eq!(
        relay::next(&relay_dir, Some(SECS), || false).unwrap(),
        Next::Prompt(FIRST_PROMPT.into())
    );
    // A turn end with no result is blocked with the nudge as the next prompt.
    assert_eq!(
        relay::end_turn(&relay_dir, Some(SECS), || false).unwrap(),
        Next::Prompt(NUDGE.into())
    );
    // Queued messages ride in the next block.
    fs::write(state.join("queue"), "captain: use sqlite\n").unwrap();
    let Next::Prompt(reason) = relay::end_turn(&relay_dir, Some(SECS), || false).unwrap() else {
        panic!("ended")
    };
    assert!(reason.contains("[1] captain: use sqlite") && reason.ends_with(NUDGE));
    // With a result, the hook allows and the process exits like a one-shot run.
    let done = Command::new(exe())
        .envs(fake_env(state))
        .args(["done", "--json", "{}"])
        .status();
    assert!(done.unwrap().success());
    assert_eq!(
        relay::end_turn(&relay_dir, Some(SECS), || false).unwrap(),
        Next::Ended
    );
    assert_exits(&tmux, &pane, 0);
    // Each end-turn is one model call, counted by the turn-end hook.
    let calls = read(state, "log")
        .lines()
        .filter(|l| *l == "calls 1")
        .count();
    assert_eq!(calls, 3);
    let quick = Some(Duration::from_millis(100));
    assert_eq!(
        relay::next(&relay_dir, quick, || false).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );

    // A driver already waiting gets the resumed harness's new prompt.
    launch.resume = true;
    launch.first_prompt = "Read .fw/resume.md and do it.";
    let waiting = {
        let dir = relay_dir.clone();
        thread::spawn(move || relay::next(&dir, Some(SECS), || false).unwrap())
    };
    thread::sleep(Duration::from_millis(100));
    tmux.open(
        "slot-1",
        &slot,
        &harness.launch_argv(&launch),
        &fake_env(state),
    )
    .unwrap();
    assert_eq!(
        waiting.join().unwrap(),
        Next::Prompt(launch.first_prompt.into())
    );

    // Replaced mid-turn by a resume with a steer: the driver's turn ends
    // (or, if it ended first, flows on) and its next prompt is the steer.
    launch.first_prompt = "Read .fw/steer.md and do it.";
    let pane = tmux
        .open(
            "slot-1",
            &slot,
            &harness.launch_argv(&launch),
            &fake_env(state),
        )
        .unwrap();
    let got = match relay::end_turn(&relay_dir, Some(SECS), || false).unwrap() {
        Next::Ended => relay::next(&relay_dir, Some(SECS), || false).unwrap(),
        prompt => prompt,
    };
    assert_eq!(got, Next::Prompt(launch.first_prompt.into()));

    // Killed with nothing after it: the session has ended, once.
    tmux.close(&pane).unwrap();
    assert_eq!(
        relay::next(&relay_dir, Some(SECS), || false).unwrap(),
        Next::Ended
    );
    assert_eq!(
        relay::next(&relay_dir, quick, || false).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    // Once its task finished no harness will come: ended for good, at once.
    for _ in 0..2 {
        assert_eq!(relay::next(&relay_dir, None, || true).unwrap(), Next::Ended);
    }

    let log = read(state, "log");
    let decisions: Vec<&str> = log.lines().filter(|l| l.starts_with("decision")).collect();
    assert_eq!(decisions.len(), 3, "{log}");
    assert!(
        decisions[0].contains("Block") && decisions[1].contains("Block"),
        "{log}"
    );
    assert_eq!(decisions[2], "decision Allow");
}

fn stub_script() {
    let dir = tempfile::tempdir().unwrap();
    let (state, slot) = (dir.path(), dir.path().join("slot"));
    fs::create_dir(&slot).unwrap();
    let headless = Headless::new(state.join("logs"));
    let script = state.join("script.json");
    fs::write(
        &script,
        r#"{"turns": [
            {"run": ["echo x > a.txt"]},
            {"then": {"exit": 3}},
            {"run": ["printf '%s' \"$FW_PROMPT\" > prompt.txt"], "then": {"done": {"summary": "added a"}}}
        ]}"#,
    )
    .unwrap();
    let harness = Stub {
        fw_bin: exe(),
        script: script.clone(),
    };
    let launch = Launch {
        session: "s1",
        model: None,
        resume: false,
        first_prompt: FIRST_PROMPT,
        edits_off: false,
    };
    let run = |launch: &Launch, code: i32| {
        let pane = headless
            .open(
                launch.session,
                &slot,
                &harness.launch_argv(launch),
                &fake_env(state),
            )
            .unwrap();
        wait_for("the stub's exit", || {
            headless.status(&pane).unwrap() == PaneStatus::Exited { code: Some(code) }
        });
    };
    // Turn 1 ends with no result (blocked), turn 2 crashes.
    run(&launch, 3);
    assert_eq!(fs::read_to_string(slot.join("a.txt")).unwrap(), "x\n");
    // The resumed stub carries on at turn 3 on the resume prompt: done, and
    // the hook allows.
    run(
        &Launch {
            resume: true,
            first_prompt: "Read .fw/resume.md and continue.",
            ..launch.clone()
        },
        0,
    );
    assert_eq!(
        fs::read_to_string(slot.join("prompt.txt")).unwrap(),
        "Read .fw/resume.md and continue."
    );
    let log = read(state, "log");
    assert!(
        log.contains(r#"done --json {"summary":"added a"}"#),
        "{log}"
    );
    let decisions: Vec<&str> = log.lines().filter(|l| l.starts_with("decision")).collect();
    assert_eq!(decisions.len(), 2, "{log}");
    assert!(
        decisions[0].starts_with("decision Block") && decisions[1] == "decision Allow",
        "{log}"
    );

    // A usage cap reports a rate limit through the failure hook and exits 1.
    fs::write(&script, r#"{"turns": [{"then": "cap"}]}"#).unwrap();
    run(
        &Launch {
            session: "s2",
            ..launch
        },
        1,
    );
    assert!(read(state, "log").contains(&format!("failure {:?}", Some(Failure::RateLimit))));
}
