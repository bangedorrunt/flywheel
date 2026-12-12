//! bd-9idgs: verify-formal discovers models, cfgs and traces from file names.
//! bd-82tyn.5: verify-spock discovers specs and traces the same way (the
//! script also keeps the everystate checks until the captain deletes them).

use flywheel_test_sandbox::TestSandbox;

#[test]
fn formal_discovery_fixture() {
    let root = env!("CARGO_MANIFEST_DIR");
    let sandbox = TestSandbox::new();
    let status = sandbox
        .command("/bin/bash")
        .env("PATH", sandbox.path_env())
        .arg(format!("{root}/scripts/test-verify-formal-discovery.sh"))
        .current_dir(root)
        .status()
        .expect("run scripts/test-verify-formal-discovery.sh");
    assert!(status.success(), "formal discovery fixture failed");
}
