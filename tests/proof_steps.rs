//! The proof harness's own two rules (bd-jp9z1.5): the suite step must run the
//! `tests/` targets for real, and `verify-mutations.sh` must never edit the tree
//! it was started from.

use flywheel_test_sandbox::TestSandbox;
use std::process::Command;

fn root() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

#[test]
fn plugin_check_fails_on_a_stale_installed_revision() {
    let sandbox = TestSandbox::new();
    let home = sandbox.root().join("home");
    let data = sandbox.root().join("data");
    let script = std::path::Path::new(root()).join("scripts/plugin-pins.sh");
    for (rel, name) in [
        ("mcp-events/claude/dist/bridge.mjs", "claude-mcp-events"),
        ("mcp-events/pi/dist/index.js", "pi-mcp-events"),
        ("mcp-events/opencode/dist/index.js", "opencode-mcp-events"),
    ] {
        let file = data.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "// tokenFile MCP_EVENTS_DELIVERY_LOG\n").unwrap();
        std::fs::write(
            file.parent().unwrap().join("REVISION"),
            format!("{}\n", pinned_rev(name)),
        )
        .unwrap();
    }
    let agy = data.join("mcp-events/agy/dist/bridge.mjs");
    std::fs::create_dir_all(agy.parent().unwrap()).unwrap();
    std::fs::write(&agy, "// tokenFile MCP_EVENTS_DELIVERY_LOG\n").unwrap();
    std::fs::write(
        agy.parent().unwrap().join("REVISION"),
        format!("{}\n", pinned_rev("agy-mcp-events")),
    )
    .unwrap();
    std::fs::create_dir_all(data.join("mcp-events/claude/.claude-plugin")).unwrap();
    std::fs::write(
        data.join("mcp-events/claude/.claude-plugin/marketplace.json"),
        r#"{"name":"flywheel","owner":{"name":"flywheel"},"plugins":[{"name":"mcp-events","source":"."}]}"#,
    )
    .unwrap();
    write_layout_probes(&data);
    // The agy probe overwrites bridge.mjs with the runnable bridge; the
    // hook markers live beside it, as in the installer output.
    std::fs::write(
        data.join("mcp-events/agy/dist/index.js"),
        "// tokenFile MCP_EVENTS_DELIVERY_LOG\n",
    )
    .unwrap();

    let check = || {
        Command::new("bash")
            .arg(&script)
            .arg("check")
            .arg(&data)
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &data)
            .output()
            .expect("run plugin-pins check")
    };
    assert!(check().status.success(), "all pinned copies present");
    std::fs::write(
        data.join("mcp-events/opencode/dist/REVISION"),
        "stale-rev\n",
    )
    .unwrap();
    let stale = check();
    assert!(
        !stale.status.success(),
        "a stale installed build must fail the check"
    );
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("installed build stale-rev, pinned"),
        "the failure names both builds: {:?}",
        String::from_utf8_lossy(&stale.stderr)
    );
}

#[test]
fn opencode_install_notice_fires_only_for_a_live_shared_server() {
    let sandbox = TestSandbox::new();
    let state = sandbox.root().join("state");
    let service = state.join("opencode/service.json");
    std::fs::create_dir_all(service.parent().unwrap()).unwrap();
    std::fs::write(
        &service,
        format!(
            "{{\"pid\":{},\"url\":\"http://127.0.0.1:1\"}}",
            std::process::id()
        ),
    )
    .unwrap();
    let run = || {
        Command::new("bash")
            .arg(std::path::Path::new(root()).join("scripts/opencode-restart-notice.sh"))
            .env("XDG_STATE_HOME", &state)
            .output()
            .expect("run notice")
    };
    let live = run();
    assert!(live.status.success());
    let err = String::from_utf8_lossy(&live.stderr);
    assert!(
        err.contains("NOTICE"),
        "loud notice on a live server: {err}"
    );
    assert!(
        state
            .join("flywheel/opencode-restart-pending.json")
            .is_file()
    );
    std::fs::write(&service, "{\"pid\":999999}").unwrap();
    let stale = run();
    let stale_err = String::from_utf8_lossy(&stale.stderr);
    assert!(
        !stale_err.contains("NOTICE"),
        "no notice for a dead server: {stale_err}"
    );
}

/// bd-events-plugins-uniform-05zl7: one monorepo pin for all four adapters.
/// `name` is only the query context for the panic; the rev always comes from
/// the single `path = "../mcp-events"` sibling (the four old per-adapter pins
/// were removed in 215a395b).
fn pinned_rev(name: &str) -> String {
    let toml = std::fs::read_to_string(std::path::Path::new(root()).join("proof.toml"))
        .expect("proof.toml");
    let needle = "path = \"../mcp-events\"";
    let mut lines = toml.lines();
    while let Some(line) = lines.next() {
        if line.trim() == needle {
            let rev = lines
                .find_map(|line| line.trim().strip_prefix("rev = \""))
                .expect("sibling rev")
                .trim_end_matches('"')
                .to_string();
            return rev;
        }
    }
    panic!("no ../mcp-events pin (queried for {name})")
}

/// The state-layout gate boots each built adapter (same probes as
/// test-plugin-pins.sh make_layout_probes, good mode): without a runnable
/// bundle the final check cannot go green.
fn write_layout_probes(data: &std::path::Path) {
    std::fs::write(
        data.join("mcp-events/pi/dist/extension.js"),
        "import {mkdirSync, writeFileSync} from 'node:fs';\nimport {dirname, join, resolve} from 'node:path';\nexport default function stubPiExtension(pi) {\n  pi.on('session_start', async (event, ctx) => {\n    const configPath = process.env.PI_MCP_EVENTS_CONFIG ?? join(ctx.cwd, '.pi', 'mcp-events.json');\n    const {readFileSync} = await import('node:fs');\n    const config = JSON.parse(readFileSync(configPath, 'utf8'));\n    const dir = resolve(dirname(configPath), config.stateDir ?? 'state');\n    mkdirSync(dir, {recursive: true});\n    writeFileSync(join(dir, 'load-marker.json'), JSON.stringify({v: 1, stateDir: dir, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));\n    writeFileSync(join(dir, 'layout.json'), JSON.stringify({v: 1}));\n  });\n  pi.on('session_shutdown', async () => {});\n}\n",
    )
    .unwrap();
    std::fs::write(
        data.join("mcp-events/claude/dist/state-probe.mjs"),
        "import {dirname, resolve} from 'node:path';\nimport {mkdirSync, writeFileSync} from 'node:fs';\nimport {join} from 'node:path';\nexport function resolveSessionStateDir(configStateDir, configPath, defaultDir) {\n  if (configStateDir !== undefined && configStateDir !== '') return resolve(dirname(configPath), configStateDir);\n  return defaultDir;\n}\nexport class SessionState {\n  constructor(dir) { this.dir = dir; }\n  async initialize() {\n    mkdirSync(this.dir, {recursive: true});\n    writeFileSync(join(this.dir, 'load-marker.json'), JSON.stringify({v: 1, stateDir: this.dir, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));\n    writeFileSync(join(this.dir, 'layout.json'), JSON.stringify({v: 1}));\n  }\n  async setCursor(k, c) {\n    writeFileSync(join(this.dir, 'cursors.json'), JSON.stringify({cursors: {[k]: {cursor: c, seq: 1}}}));\n  }\n}\n",
    )
    .unwrap();
    std::fs::write(
        data.join("mcp-events/opencode/dist/testing.js"),
        "import {dirname, resolve} from 'node:path';\nimport {mkdirSync, writeFileSync} from 'node:fs';\nimport {join} from 'node:path';\nexport function defaultStateDir(directory, configured) {\n  if (configured) return resolve(directory, configured);\n  return directory;\n}\nexport function writeLoadMarker(dir, marker) {\n  mkdirSync(dir, {recursive: true});\n  writeFileSync(join(dir, 'load-marker.json'), JSON.stringify({v: 1, stateDir: dir, pid: 1, ppid: 1, startedAt: new Date().toISOString(), ...marker}));\n}\nexport class WatchManager {\n  constructor(options, directory) { this.dir = defaultStateDir(directory, options.stateDir); }\n  async start() {\n    mkdirSync(this.dir, {recursive: true});\n    writeFileSync(join(this.dir, 'layout.json'), JSON.stringify({v: 1}));\n  }\n}\n",
    )
    .unwrap();
    std::fs::write(
        data.join("mcp-events/agy/dist/bridge.mjs"),
        "import {mkdirSync, writeFileSync} from 'node:fs';\nimport {join} from 'node:path';\nlet buf = '';\nprocess.stdin.on('data', chunk => {\n  buf += chunk.toString();\n  let idx;\n  while ((idx = buf.indexOf('\\n')) !== -1) {\n    const line = buf.slice(0, idx).trim();\n    buf = buf.slice(idx + 1);\n    if (!line) continue;\n    const msg = JSON.parse(line);\n    if (msg.method === 'initialize') {\n      process.stdout.write(JSON.stringify({jsonrpc: '2.0', id: msg.id, result: {protocolVersion: '2024-11-05', capabilities: {}, serverInfo: {name: 'stub', version: '0'}}}) + '\\n');\n    } else if (msg.method === 'tools/call') {\n      const root = process.env.MCP_EVENTS_STATE_DIR;\n      const target = join(root, '');\n      mkdirSync(target, {recursive: true});\n      writeFileSync(join(target, 'load-marker.json'), JSON.stringify({v: 1, stateDir: root, pid: 1, ppid: 1, startedAt: new Date().toISOString()}));\n      process.stdout.write(JSON.stringify({jsonrpc: '2.0', id: msg.id, result: {content: [{type: 'text', text: '{}'}]}}) + '\\n');\n    }\n  }\n});\n",
    )
    .unwrap();
}

/// bd-b3j7x: every script witness runs under TestSandbox. A fake `toron`
/// first on PATH records its argv, so clean-proof's red-mail leg can never
/// reach the live daemon and the witness can assert where the mail went.
fn sandboxed_bash(root: &str, script: &str) -> Command {
    let sandbox = Box::leak(Box::new(TestSandbox::new()));
    let fake = sandbox.bin_dir().join("toron");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "${TORON_FAKE_LOG:?}"
exit 0
"#,
    )
    .expect("fake toron");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
            .expect("fake toron mode");
    }
    let mut cmd = sandbox.command("bash");
    cmd.arg(format!("{root}/scripts/{script}"))
        .current_dir(root)
        .env("PATH", sandbox.path_env())
        // Witnesses read the shipped source through FLYWHEEL_SOURCE; the
        // sandbox's stub src/ exists only to keep an errant install harmless.
        .env("FLYWHEEL_SOURCE", root)
        .env("TORON_FAKE_LOG", sandbox.root().join("toron-calls.log"));
    cmd
}

/// clean-proof's suite step ran only `--bin flywheel`, so 42 integration test
/// files were compiled by `no-run` and never executed: `tests/cli_help_golden`
/// was red at HEAD while a proof was green.
#[test]
fn proof_suite_step_runs_the_tests_directory() {
    let src = std::fs::read_to_string(format!("{}/scripts/clean-proof.sh", root()))
        .expect("scripts/clean-proof.sh");
    let step = src
        .lines()
        .find(|line| line.contains("run_parallel_step suite "))
        .expect("a suite step exists");
    assert!(
        step.contains("--tests"),
        "the suite step must run the tests/ targets too (bd-jp9z1.5): {step}"
    );
}

/// bd-9dxjt: the proof must build into a REAL target dir it owns. mbx's default
/// `target` is a symlink into its shared managed cache, which any lane's `mbx
/// gc` can evict mid-proof; the suite's self-spawning tests (`current_exe`)
/// then fail with ENOENT because their binary was unlinked under a running
/// process. A proof-owned CARGO_TARGET_DIR is not a managed target, so no sweep
/// can reach it. This asserts the structural guard, not the code under test.
#[test]
fn proof_builds_into_a_target_dir_it_owns() {
    let clean = std::fs::read_to_string(format!("{}/scripts/clean-proof.sh", root()))
        .expect("scripts/clean-proof.sh");
    assert!(
        clean.contains(r#"export CARGO_TARGET_DIR="$TMP/target""#),
        "the proof must export a real, proof-owned CARGO_TARGET_DIR (bd-9dxjt); \
         mbx's managed target is a symlink a concurrent sweep can evict"
    );
    assert!(
        clean.contains(r#"[ -L "$CARGO_TARGET_DIR" ]"#),
        "the proof must fail loudly if mbx turned the target back into a swept symlink"
    );
}

/// bd-proof-toron-bin: the suite step builds the pinned sibling toron and the
/// tests that need it pass; the mutation stage runs in verify-mutations' own
/// scratch export, whose ../toron is now (bd-5j8ri) the PINNED sibling source.
/// Proven at
/// f5971320: adr0027-s1-receipts passed the suite and its mutation control
/// panicked with "toron CLI not found at <export>/flywheel/../toron/...".
/// clean-proof must hand the built path to the mutation stage, and the
/// isolation re-exec must keep it absolute.
#[test]
fn proof_mutation_stage_hands_the_built_toron_to_the_mutations() {
    let clean = std::fs::read_to_string(format!("{}/scripts/clean-proof.sh", root()))
        .expect("scripts/clean-proof.sh");
    // The handed-over path must be a file the PROOF owns. In the export,
    // toron/target is a symlink into mbx's shared cache, which mbx evicts
    // during a multi-hour proof: proof38 handed over a path that dangled
    // ("run failed: NotFound" at tests/adr0027_slice1.rs:121).
    assert!(
        clean.contains(r#"cp "$TMP/toron/target/debug/toron" "$TMP/bin/toron""#),
        "clean-proof must copy the built CLI out of the evictable target dir"
    );
    assert!(
        clean.contains(r#"TORON_BIN_BUILT="$TMP/bin/toron""#),
        "and hand over the copy, not a path inside the shared cache"
    );
    assert!(
        !clean.contains(r#"TORON_BIN_BUILT="$TMP/toron/target/debug/toron""#),
        "the target path may dangle by the time the mutation stage runs"
    );
    assert!(
        clean.contains(r#"[ -n "$TORON_BIN_BUILT" ] && proof_env+=("TORON_BIN=$TORON_BIN_BUILT")"#),
        "the mutation stage must receive TORON_BIN"
    );
    assert!(
        clean.contains(r#"env "${proof_env[@]}" bash scripts/verify-mutations.sh"#),
        "and that environment must be the one the harness runs under"
    );
    let harness = std::fs::read_to_string(format!("{}/scripts/verify-mutations.sh", root()))
        .expect("scripts/verify-mutations.sh");
    assert!(
        harness.contains(r#"TORON_BIN="$toron_bin" VERIFY_MUTATIONS_IN_EXPORT=1 exec"#),
        "the isolation re-exec must keep the caller's absolute TORON_BIN"
    );
}

/// The reservation board's fence (bd-0uzrq.12): the Rust fix lives in toron
/// (@51e27bde, pinned), and this model is what says a truncated read may not
/// grant. TLC runs in verify-formal, not in this gate, so this pins the two
/// halves that would otherwise drift silently: the grant guard and the
/// registration of both violations.
#[test]
fn proof_reservation_board_model_fences_the_grant() {
    let models = format!("{}/.agents/skills/verify-protocol-tla/models", root());
    let model = std::fs::read_to_string(format!("{models}/ReservationBoard.tla"))
        .expect("ReservationBoard.tla");
    assert!(
        model.contains(
            r#"[] OTHER                    -> v.status = "complete" /\ v.seen = {} /\ held = {}"#
        ),
        "a grant must need a complete read AND an empty board (the per-coordinate lock)"
    );
    let formal = std::fs::read_to_string(format!("{}/scripts/verify-formal.sh", root()))
        .expect("scripts/verify-formal.sh");
    assert!(
        formal.contains("for tla in \"$MODELS\"/*.tla"),
        "the model must be discovered positively in verify-formal"
    );
    assert!(
        formal.contains("for cfg in \"$MODELS\"/*.broken-*.cfg"),
        "broken cfgs must be discovered in verify-formal"
    );
    for (broken, invariant) in [
        ("broken-truncated-grants", "NoGrantWithoutCompleteBoard"),
        ("broken-no-refresh", "AtMostOneHolder"),
    ] {
        let cfg = std::fs::read_to_string(format!("{models}/ReservationBoard.{broken}.cfg"))
            .unwrap_or_else(|_| panic!("the {broken} fixture must exist"));
        assert_eq!(
            cfg.lines().next(),
            Some(format!("\\* expect: {invariant}").as_str()),
            "the {broken} fixture must name {invariant} on its first line"
        );
    }
}

/// The harness edits source in place. Started from a shared working tree it
/// planted mutants under every other lane's build; one of them ran the real
/// launchctl. It must run in its own scratch export instead.
#[test]
fn proof_verify_mutations_never_edits_the_shared_tree() {
    let status = sandboxed_bash(root(), "test-verify-mutations-isolation.sh")
        .status()
        .expect("run scripts/test-verify-mutations-isolation.sh");
    assert!(
        status.success(),
        "scripts/test-verify-mutations-isolation.sh failed"
    );
}

/// bd-5j8ri: a verify-mutations scratch export must carry the siblings pinned
/// by the revision under test, so another lane's dirty toron worktree cannot
/// turn a flywheel mutant green or unbuildable.
#[test]
fn proof_verify_mutations_exports_pinned_siblings() {
    let status = sandboxed_bash(root(), "test-verify-mutations-pinned-siblings.sh")
        .status()
        .expect("run scripts/test-verify-mutations-pinned-siblings.sh");
    assert!(
        status.success(),
        "scripts/test-verify-mutations-pinned-siblings.sh failed"
    );
}

/// bd-feu67: a mutation is proof only when the NAMED test failed, not when
/// its name appears in a passing line beside another test's failure.
#[test]
fn proof_verify_mutations_credits_only_the_named_test() {
    let status = sandboxed_bash(root(), "test-verify-mutations-expected-test.sh")
        .status()
        .expect("run expected-test witness");
    assert!(status.success(), "expected-test verdict witness failed");
}

/// bd-08t3o: the pinned-siblings witness must ignore a build dir inherited
/// from the outer proof, or clean-proof reuses the outer export and the
/// witness becomes a no-op that fails for the wrong reason.
#[test]
fn proof_verify_mutations_ignores_an_inherited_build_dir() {
    let status = sandboxed_bash(root(), "test-verify-mutations-pinned-siblings.sh")
        .env("VERIFY_MUTATIONS_BUILD_DIR", "/tmp/fw-proof-stale/mut-tree")
        .env("VERIFY_MUTATIONS_TARGET_DIR", "/tmp/fw-proof-stale/target")
        .env("VERIFY_MUTATIONS_EXPORT_ROOT", "/tmp/fw-proof-stale/export")
        .env("VERIFY_MUTATIONS_IN_EXPORT", "1")
        .status()
        .expect("run pinned-siblings with a proof env");
    assert!(
        status.success(),
        "the witness inherited the proof build dir"
    );
}

/// bd-3681w: a kept proof export is for the captain's install. Letting every
/// kept `fw-proof.*` directory accumulate filled the disk and killed proof44.
/// bd-j45zo: exclude the kept export by basename, not by a path string whose
/// spelling changes when TMPDIR ends in '/'.
#[test]
fn proof_clean_proof_keep_prunes_older_exports() {
    let src = std::fs::read_to_string(format!("{}/scripts/clean-proof.sh", root()))
        .expect("scripts/clean-proof.sh");
    assert!(
        src.contains(r#"! -name "$(basename "$TMP")""#),
        "clean-proof must exclude the kept export by basename (bd-j45zo)"
    );
    assert!(
        src.contains(r#"if [ "$status" -eq 0 ]"#),
        "pruning must run only after a green proof (bd-j45zo)"
    );
}

/// bd-j45zo: a trailing-slash TMPDIR made `! -path "$TMP"` delete the export
/// proof46 had just kept, leaving nothing to install. The shell fixture drives
/// both that case and the red-proof case with the real cleanup() in play.
#[test]
fn proof_clean_proof_keep_survives_trailing_slash_tmpdir() {
    let status = sandboxed_bash(root(), "test-clean-proof-keep.sh")
        .status()
        .expect("run scripts/test-clean-proof-keep.sh");
    assert!(status.success(), "scripts/test-clean-proof-keep.sh failed");
}

/// bd-6setu.18: a TEST_FILTER that matches no #[test] runs zero tests, so its
/// spec reads VACUOUS instead of RED and the mutants are silently lost. The
/// needle gate must refuse it, and the fixture drives both halves.
#[test]
fn proof_verify_needles_refuses_a_dead_test_filter() {
    let status = sandboxed_bash(root(), "test-verify-needles-filters.sh")
        .status()
        .expect("run scripts/test-verify-needles-filters.sh");
    assert!(
        status.success(),
        "scripts/test-verify-needles-filters.sh failed"
    );
}

/// bd-m97cj: a mutation whose expect= is outside TEST_FILTER reads VACUOUS.
#[test]
fn proof_verify_needles_refuses_an_unselected_expect() {
    let out = sandboxed_bash(root(), "test-verify-needles-expect-filter.sh")
        .output()
        .expect("run scripts/test-verify-needles-expect-filter.sh");
    assert!(
        out.status.success(),
        "scripts/test-verify-needles-expect-filter.sh failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every quality-gate leg denies warnings (bd-0uzrq.4). A plain `cargo check`
/// compiled src/cmd/crew.rs:919's dead binding and reported success; only the
/// `-D warnings` build caught it.
#[test]
fn proof_every_gate_leg_denies_warnings() {
    let src = std::fs::read_to_string(format!("{}/scripts/verify-clippy.sh", root()))
        .expect("scripts/verify-clippy.sh");
    assert!(
        src.lines()
            .any(|l| l.contains("export RUSTFLAGS=") && l.contains("-D warnings")),
        "the gates must export RUSTFLAGS with -D warnings for every leg"
    );
    let mut legs = 0;
    for line in src.lines() {
        let line = line.trim();
        if !(line.contains("cargo check") || line.contains("cargo clippy")) {
            continue;
        }
        legs += 1;
        if line.contains("cargo clippy") {
            assert!(
                line.contains("-D warnings"),
                "clippy must deny warnings on its own line: {line}"
            );
        }
    }
    assert!(legs >= 4, "expected every gate leg, found {legs}");
}

/// The mutation harness must call an aborted run what it is (bd-0uzrq.24 /
/// proof33): a breach that panicked during unwind aborted the process, and
/// NO-RESULTS sent the reader hunting a CARGO_ARGS bug that did not exist.
#[test]
fn proof_mutation_harness_classifies_an_abort() {
    let out = sandboxed_bash(root(), "verify-mutations.sh")
        .arg("--self-test")
        .output()
        .expect("run the mutation harness self-test");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "self-test failed: {text}");
    assert!(
        text.contains("ABORTED      a run that aborts after starting"),
        "the harness must classify an abort as ABORTED: {text}"
    );
    assert!(
        text.contains("the abort names the test that was running"),
        "the ABORTED verdict must name the running test: {text}"
    );
}

/// bd-xwn96: fail-fast, the receipt's failing-spec field and the shared crew
/// witness cache are all cheap to prove without a full proof run.
#[test]
fn proof_mutation_failfast_and_crew_cache() {
    let status = sandboxed_bash(root(), "test-proof-mutation-failfast.sh")
        .status()
        .expect("run scripts/test-proof-mutation-failfast.sh");
    assert!(status.success(), "proof mutation failfast test failed");
}

/// bd-2gxup: a stale committed Cargo.lock fails the proof at the build step.
#[test]
fn a_stale_lockfile_fails_the_proof_build_step() {
    let status = sandboxed_bash(root(), "test-proof-lock-stale.sh")
        .status()
        .expect("run scripts/test-proof-lock-stale.sh");
    assert!(status.success(), "stale Cargo.lock witness failed");
}

/// bd-9os20: the Claude plugin must load from its installed path and stack.sh
/// must copy it there; both are checkable without a live Claude seat.
/// bd-p7oim: the proof receipt must carry per-step wall time, so a slow suite
/// can be found from the receipt instead of reading each step's log.
#[test]
fn proof_receipt_records_each_step_seconds() {
    let status = sandboxed_bash(root(), "test-proof-step-secs.sh")
        .status()
        .expect("run scripts/test-proof-step-secs.sh");
    assert!(status.success(), "proof receipt timing witness failed");
}

/// bd-p7oim: a green sibling suite at a pinned rev must be cached by rev, so a
/// later proof at the same rev skips the slow suite but still records it.
#[test]
fn proof_sibling_suite_caches_by_rev() {
    let status = sandboxed_bash(root(), "test-proof-sibling-cache.sh")
        .status()
        .expect("run scripts/test-proof-sibling-cache.sh");
    assert!(status.success(), "sibling suite cache witness failed");
}

/// bd-p7oim: independent suites must overlap once the build is done.
#[test]
fn proof_suites_run_concurrently() {
    let status = sandboxed_bash(root(), "test-proof-parallel.sh")
        .status()
        .expect("run scripts/test-proof-parallel.sh");
    assert!(status.success(), "parallel suite witness failed");
}

/// bd-p7oim: tests in changed files run before the long suite.
#[test]
fn proof_changed_file_tests_run_first() {
    let status = sandboxed_bash(root(), "test-proof-changed-tests.sh")
        .status()
        .expect("run scripts/test-proof-changed-tests.sh");
    assert!(status.success(), "changed-file test witness failed");
}

/// bd-0jaqn: the changed-file step must emit cargo-valid invocations — libtest
/// flags after `--`, full module paths under --bin, --test <x> for top-level
/// tests/<x>.rs — and fail loudly on zero tests.
#[test]
fn changed_file_tests_select_targets_and_fail_on_zero() {
    let status = sandboxed_bash(root(), "test-clean-proof-changed-tests.sh")
        .status()
        .expect("run scripts/test-clean-proof-changed-tests.sh");
    assert!(status.success(), "changed-file selection witness failed");
}

/// bd-events-plugin-pins-5h110: the install check fails closed when a bundle
/// is missing, and agy resolves under the data home, never the real HOME.
#[test]
fn plugin_backup_goes_to_backup_root_not_plugins_dir() {
    let sandbox = TestSandbox::new();
    let home = sandbox.root().join("home");
    let state = sandbox.root().join("state");
    let data = sandbox.root().join("data");
    let dest = home.join(".gemini/config/plugins/mcp-events");
    std::fs::create_dir_all(&dest).expect("agy plugin dir");
    std::fs::write(dest.join("old.txt"), "old").expect("old bundle");
    let script = std::path::Path::new(root()).join("scripts/plugin-pins.sh");
    let moved = Command::new("bash")
        .arg(&script)
        .arg("aside")
        .arg(&dest)
        .env("HOME", &home)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_DATA_HOME", &data)
        .output()
        .expect("run plugin-pins aside");
    assert!(
        moved.status.success(),
        "aside must move: {:?}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert!(!dest.exists(), "the plugins dir holds no replaced copy");
    let backup = state.join("flywheel/plugin-backups/agy");
    let kept = std::fs::read_dir(&backup)
        .expect("backup root")
        .filter_map(std::result::Result::ok)
        .any(|entry| entry.path().join("mcp-events").join("old.txt").is_file());
    assert!(kept, "the old copy is kept under the backup root");
}

#[test]
fn plugin_installs_report_and_relocate_same_name_copies() {
    let sandbox = TestSandbox::new();
    let home = sandbox.root().join("home");
    let data = sandbox.root().join("data");
    let state = sandbox.root().join("state");
    let script = std::path::Path::new(root()).join("scripts/plugin-pins.sh");

    let write_bundle = |dir: &std::path::Path, name: &str| {
        let dist = dir.join("dist");
        std::fs::create_dir_all(&dist).expect("bundle dist");
        std::fs::write(
            dist.join("index.js"),
            "// tokenFile and MCP_EVENTS_DELIVERY_LOG hooks\n",
        )
        .expect("bundle js");
        std::fs::write(dist.join("REVISION"), format!("{}\n", pinned_rev(name))).expect("rev");
    };
    for (rel, name) in [
        ("mcp-events/claude", "claude-mcp-events"),
        ("mcp-events/pi", "pi-mcp-events"),
        ("mcp-events/opencode", "opencode-mcp-events"),
    ] {
        write_bundle(&data.join(rel), name);
    }
    // The claude install doubles as a local marketplace; the installer owns
    // the manifest next to the pinned build.
    std::fs::create_dir_all(data.join("mcp-events/claude/.claude-plugin")).unwrap();
    std::fs::write(
        data.join("mcp-events/claude/.claude-plugin/marketplace.json"),
        r#"{"name":"flywheel","owner":{"name":"flywheel"},"plugins":[{"name":"mcp-events","source":"."}]}"#,
    )
    .unwrap();
    let agy = data.join("mcp-events/agy");
    write_bundle(&agy, "agy-mcp-events");
    let backup = data.join("flywheel/plugins/agy-mcp-events.backup.20261127120000");
    write_bundle(&backup, "agy-mcp-events");
    // Pre-unification installs are still loadable until relocated: the check
    // must name them, and relocate must move them to the backup area intact.
    let stale_old = data.join("flywheel/plugins/opencode-mcp-events");
    write_bundle(&stale_old, "opencode-mcp-events");
    let legacy_claude = data.join("flywheel/plugins/claude-flywheel");
    write_bundle(&legacy_claude, "claude-mcp-events");
    let legacy_pi = data.join("flywheel/extensions/pi-flywheel-events");
    write_bundle(&legacy_pi, "pi-mcp-events");
    // The state-layout gate boots each built adapter: without a runnable
    // bundle the final check cannot go green.
    write_layout_probes(&data);

    let run = |verb: &str| {
        Command::new("bash")
            .arg(&script)
            .arg(verb)
            .arg(&data)
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_STATE_HOME", &state)
            .output()
            .expect("run plugin-pins")
    };
    let bad = run("check");
    assert!(
        !bad.status.success(),
        "a backup in the plugins dir must fail the check"
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("backup still in plugins dir"),
        "the failure names the clash: {:?}",
        String::from_utf8_lossy(&bad.stderr)
    );

    let moved = run("relocate");
    assert!(
        moved.status.success(),
        "relocate must move, not delete: {:?}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert!(!backup.exists(), "the agy backup left the plugins dir");
    assert!(
        !legacy_claude.exists(),
        "the legacy claude hook left the load path"
    );
    assert!(
        !legacy_pi.exists(),
        "the legacy pi extension left the load path"
    );
    assert!(
        !stale_old.exists(),
        "the pre-unification install left the load path"
    );
    assert!(
        state.join("flywheel/plugin-backups/agy").is_dir(),
        "the agy backup is kept in the backup area"
    );
    assert!(
        state.join("flywheel/plugin-backups/mcp-events").is_dir(),
        "the pre-unification install is kept in the backup area, not deleted"
    );

    let good = run("check");
    assert!(
        good.status.success(),
        "check passes after relocation: {:?}",
        String::from_utf8_lossy(&good.stderr)
    );
    let out = String::from_utf8_lossy(&good.stdout);
    for name in [
        "claude-mcp-events",
        "pi-mcp-events",
        "opencode-mcp-events",
        "mcp-events",
    ] {
        assert!(
            out.contains(name),
            "check reports the loaded copy {name}: {out}"
        );
    }
    // A stale pre-unification install that shows up later still fails closed
    // with its own message (not the generic backup clash).
    write_bundle(&stale_old, "opencode-mcp-events");
    let stale = run("check");
    assert!(
        !stale.status.success(),
        "a stale pre-unification install fails the check"
    );
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("stale pre-unification install"),
        "the failure names the old layout: {:?}",
        String::from_utf8_lossy(&stale.stderr)
    );
}

/// bd-events-plugin-pins-5h110: the install check fails closed when a bundle
/// is missing, and agy resolves under the data home, never the real HOME.
#[test]
fn plugin_pins_stamp_the_pinned_revision_in_both_install_paths() {
    let sandbox = TestSandbox::new();
    let home = sandbox.root().join("home");
    let data = sandbox.root().join("data");
    let state = sandbox.root().join("state");
    // Runtime cwd, not env!("CARGO_MANIFEST_DIR"): a cached test binary must
    // still read the script from the tree under mutation.
    let script = std::env::current_dir()
        .expect("cwd")
        .join("scripts/plugin-pins.sh");
    // The installer must own the stamp; a plugin's own build may omit it.
    let installer = std::fs::read_to_string(&script).expect("installer source");
    assert!(
        installer.contains("> \"$dest/dist/REVISION\""),
        "installer must stamp each pinned build itself"
    );
    let run = |verb: &str, arg: &std::path::Path| {
        Command::new("bash")
            .arg(&script)
            .arg(verb)
            .arg(arg)
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_STATE_HOME", &state)
            .output()
            .expect("run plugin-pins")
    };

    let built = run("build", &data);
    assert!(
        built.status.success(),
        "build path must stamp and pass: {:?}",
        String::from_utf8_lossy(&built.stderr)
    );
    for (rel, name) in [
        ("mcp-events/claude", "claude-mcp-events"),
        ("mcp-events/pi", "pi-mcp-events"),
        ("mcp-events/opencode", "opencode-mcp-events"),
    ] {
        let stamped = std::fs::read_to_string(data.join(rel).join("dist/REVISION"))
            .expect("build-path REVISION");
        assert_eq!(
            stamped.trim(),
            pinned_rev(name),
            "{name} REVISION must be the pinned build"
        );
    }
    let agy_revision =
        std::fs::read_to_string(data.join("mcp-events/agy/dist/REVISION")).expect("agy REVISION");
    assert_eq!(agy_revision.trim(), pinned_rev("agy-mcp-events"));

    let src = sandbox.root().join("prebuilt-src");
    let pre_data = sandbox.root().join("prebuilt-data");
    for (rel, _name) in [
        ("mcp-events/claude", "claude-mcp-events"),
        ("mcp-events/pi", "pi-mcp-events"),
        ("mcp-events/opencode", "opencode-mcp-events"),
    ] {
        let dist = src.join(rel).join("dist");
        std::fs::create_dir_all(&dist).expect("prebuilt bundle");
        std::fs::write(
            dist.join("index.js"),
            "// tokenFile and MCP_EVENTS_DELIVERY_LOG hooks\n",
        )
        .expect("prebuilt js");
    }
    let agy_src = src.join(".gemini/config/plugins/mcp-events/dist");
    std::fs::create_dir_all(&agy_src).expect("prebuilt agy bundle");
    std::fs::write(
        agy_src.join("index.js"),
        "// tokenFile and MCP_EVENTS_DELIVERY_LOG hooks\n",
    )
    .expect("prebuilt agy js");
    let installed = Command::new("bash")
        .arg(&script)
        .arg("prebuilt-install")
        .arg(&src)
        .arg(&pre_data)
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &pre_data)
        .env("XDG_STATE_HOME", &state)
        .output()
        .expect("run prebuilt-install");
    assert!(
        installed.status.success(),
        "prebuilt path must stamp and pass: {:?}",
        String::from_utf8_lossy(&installed.stderr)
    );
    for (rel, name) in [
        ("mcp-events/claude", "claude-mcp-events"),
        ("mcp-events/pi", "pi-mcp-events"),
        ("mcp-events/opencode", "opencode-mcp-events"),
    ] {
        let stamped = std::fs::read_to_string(pre_data.join(rel).join("dist/REVISION"))
            .expect("prebuilt-path REVISION");
        assert_eq!(stamped.trim(), pinned_rev(name), "{name} prebuilt stamp");
    }
    // The old prebuilt layout carries agy under .gemini; the installer folds
    // it into the canonical data-home path and stamps it there.
    let agy_prebuilt = std::fs::read_to_string(pre_data.join("mcp-events/agy/dist/REVISION"))
        .expect("prebuilt-path agy REVISION");
    assert_eq!(
        agy_prebuilt.trim(),
        pinned_rev("agy-mcp-events"),
        "agy prebuilt stamp"
    );
    assert!(
        !pre_data.join(".gemini").exists(),
        "no orphan .gemini tree left in the data home"
    );
}

/// bd-events-plugins-uniform-05zl7: the live-gate install witness. The RETURN
/// trap must stay inside build and a sandboxed build must never touch HOME;
/// both failed first against the pre-fix script.
#[test]
fn plugin_pins_live_gate_install_witness() {
    let out = sandboxed_bash(root(), "test-plugin-pins.sh")
        .output()
        .expect("run scripts/test-plugin-pins.sh");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "install witness failed: {text}");
    for marker in [
        "T1: build returns through an outer function",
        "T2: sandboxed build installs agy under the data home",
        "T3: archive build hands FLYWHEEL_PLUGIN_REV",
        "T4: sync-home replaces the live copy",
        "T5: do_plugins returns to its caller",
        "T6: install heals an older live agy",
        "T7: install creates a missing live agy",
        "T8: broken plugins fail the install with the live stack untouched",
    ] {
        assert!(
            text.contains(marker),
            "witness must report {marker}: {text}"
        );
    }
}

/// bd-events-plugins-uniform-05zl7: the plugin-pins gate keys on the unified
/// ../mcp-events checkout. A present checkout runs the step; a pinned-but-absent
/// checkout must fail loudly instead of silently skipping it (the retired
/// four-dir gate skipped always).
#[test]
fn plugin_pins_guard_runs_for_unified_checkout_and_fails_loudly_without_it() {
    let sandbox = TestSandbox::new();
    let lib = std::env::current_dir()
        .expect("cwd")
        .join("scripts/proof-lib.sh");
    let guard = |root: &std::path::Path| {
        let out = Command::new("bash")
            .arg("-c")
            .arg(format!(". '{}'; plugin_pins_guard \"$1\"", lib.display()))
            .arg("plugin_pins_guard")
            .arg(root)
            .output()
            .expect("run plugin_pins_guard");
        assert!(
            out.status.success(),
            "guard must exit 0: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_string()
    };
    let fleet = sandbox.root().join("fleet");
    let root = fleet.join("root");
    std::fs::create_dir_all(&root).expect("root");
    let pin = "[[sibling]]\npath = \"../mcp-events\"\nrev = \"abc123\"\n";
    // Pinned and present: run the step.
    std::fs::write(root.join("proof.toml"), pin).expect("pin");
    std::fs::create_dir_all(fleet.join("mcp-events")).expect("checkout");
    assert_eq!(guard(&root), "run");
    // Pinned but absent: fail loudly, never silently skip.
    std::fs::remove_dir(fleet.join("mcp-events")).expect("remove checkout");
    assert_eq!(guard(&root), "missing");
    // Neither pinned nor present: nothing to prove.
    std::fs::write(root.join("proof.toml"), "[mutations]\n").expect("unpin");
    assert_eq!(guard(&root), "unpinned");
}

#[test]
fn proof_plugin_installs_fail_fast_on_a_missing_bundle() {
    let sandbox = TestSandbox::new();
    let home = sandbox.root().join("home");
    let data = sandbox.root().join("data");
    let script = std::path::Path::new(root()).join("scripts/plugin-pins.sh");
    let check = || {
        Command::new("bash")
            .arg(&script)
            .arg("check")
            .arg(&data)
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &data)
            .output()
            .expect("run plugin-pins check")
    };
    let missing = check();
    assert!(
        !missing.status.success(),
        "a missing copy must fail the proof"
    );
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("missing install"),
        "the failure names the missing copy: {:?}",
        String::from_utf8_lossy(&missing.stderr)
    );
    for (rel, name) in [
        ("mcp-events/claude/dist/bridge.mjs", "claude-mcp-events"),
        ("mcp-events/pi/dist/index.js", "pi-mcp-events"),
        ("mcp-events/opencode/dist/index.js", "opencode-mcp-events"),
    ] {
        let file = data.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "// tokenFile MCP_EVENTS_DELIVERY_LOG\n").unwrap();
        std::fs::write(
            file.parent().unwrap().join("REVISION"),
            format!("{}\n", pinned_rev(name)),
        )
        .unwrap();
    }
    let agy = data.join("mcp-events/agy/dist/bridge.mjs");
    assert!(
        !check().status.success(),
        "no agy bundle under the data home still fails"
    );
    std::fs::create_dir_all(agy.parent().unwrap()).unwrap();
    std::fs::write(&agy, "// tokenFile MCP_EVENTS_DELIVERY_LOG\n").unwrap();
    std::fs::write(
        agy.parent().unwrap().join("REVISION"),
        format!("{}\n", pinned_rev("agy-mcp-events")),
    )
    .unwrap();
    std::fs::create_dir_all(data.join("mcp-events/claude/.claude-plugin")).unwrap();
    std::fs::write(
        data.join("mcp-events/claude/.claude-plugin/marketplace.json"),
        r#"{"name":"flywheel","owner":{"name":"flywheel"},"plugins":[{"name":"mcp-events","source":"."}]}"#,
    )
    .unwrap();
    write_layout_probes(&data);
    // The agy probe overwrites bridge.mjs with the runnable bridge; the
    // hook markers live beside it, as in the installer output.
    std::fs::write(
        data.join("mcp-events/agy/dist/index.js"),
        "// tokenFile MCP_EVENTS_DELIVERY_LOG\n",
    )
    .unwrap();
    assert!(check().status.success(), "all pinned copies present");
    for (name, marker) in [
        ("claude", "MCP_EVENTS_DELIVERY_LOG"),
        ("pi", "tokenFile"),
        ("opencode", "MCP_EVENTS_DELIVERY_LOG"),
        ("agy", "tokenFile"),
    ] {
        let file = match name {
            "claude" => data.join("mcp-events/claude/dist/bridge.mjs"),
            "pi" => data.join("mcp-events/pi/dist/index.js"),
            "opencode" => data.join("mcp-events/opencode/dist/index.js"),
            _ => data.join("mcp-events/agy/dist/index.js"),
        };
        assert!(
            file.is_file(),
            "{name} copy resolves under the injected root"
        );
        let stub = std::fs::read_to_string(&file).unwrap().replace(marker, "");
        std::fs::write(&file, stub).unwrap();
        let bad = check();
        assert!(
            !bad.status.success(),
            "{name} without {marker} must fail fast: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        std::fs::write(&file, "// tokenFile MCP_EVENTS_DELIVERY_LOG\n").unwrap();
    }
}

#[test]
fn proof_plugin_build_uses_the_real_repo_root_and_names_a_missing_rev() {
    let sandbox = TestSandbox::new();
    let real_root = sandbox.root().join("workspace/flywheel");
    let sibling = sandbox.root().join("workspace/mcp-events");
    std::fs::create_dir_all(&real_root).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&sibling)
        .status()
        .unwrap();
    std::fs::write(sibling.join("package.json"), "{}\n").unwrap();
    std::process::Command::new("git")
        .current_dir(&sibling)
        .args([
            "-c",
            "user.name=probe",
            "-c",
            "user.email=probe@example.test",
            "add",
            ".",
        ])
        .status()
        .unwrap();
    std::process::Command::new("git")
        .current_dir(&sibling)
        .args([
            "-c",
            "user.name=probe",
            "-c",
            "user.email=probe@example.test",
            "commit",
            "-q",
            "-m",
            "probe",
        ])
        .status()
        .unwrap();
    let script = std::path::Path::new(root()).join("scripts/plugin-pins.sh");
    let out = Command::new("bash")
        .arg(&script)
        .arg("build")
        .arg(sandbox.root().join("data"))
        .env("CLEAN_PROOF_REPO_ROOT", &real_root)
        // build ignores the install-only override; it must still refuse this
        // archive for its missing lockfile.
        .env("FLYWHEEL_PLUGIN_PREBUILT", sandbox.root())
        .output()
        .expect("run plugin-pins build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a missing pinned rev must fail fast");
    assert!(
        stderr.contains(&pinned_rev("mcp-events")) && stderr.contains("mcp-events"),
        "the failure names the repo and rev: {stderr}"
    );
}

#[test]
fn proof_plugin_archive_without_a_lockfile_is_refused() {
    let sandbox = TestSandbox::new();
    let archive = sandbox.root().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("package.json"), "{}\n").unwrap();
    // Stub git to hand the build our archive; stub npm so a broken lockfile
    // check cannot hide behind a missing tool.
    let fake_git = sandbox.bin_dir().join("git");
    std::fs::write(
        &fake_git,
        "#!/bin/sh\ncase \"$*\" in *archive*) exec tar -c -C \"$FAKE_ARCHIVE\" . ;; *cat-file*) exit 0 ;; esac\nexit 1\n",
    )
    .unwrap();
    let fake_npm = sandbox.bin_dir().join("npm");
    std::fs::write(&fake_npm, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    for stub in [&fake_git, &fake_npm] {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = Command::new("bash")
        .arg(std::path::Path::new(root()).join("scripts/plugin-pins.sh"))
        .arg("build")
        .arg(sandbox.root().join("data"))
        .env("PATH", sandbox.path_env())
        .env("FAKE_ARCHIVE", &archive)
        .env(
            "CLEAN_PROOF_REPO_ROOT",
            sandbox.root().join("workspace/flywheel"),
        )
        .output()
        .expect("run plugin-pins build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "an archive without a lockfile must fail"
    );
    assert!(
        stderr.contains("package-lock.json"),
        "the failure names the lockfile: {stderr}"
    );
}
