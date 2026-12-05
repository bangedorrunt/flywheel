use flywheel_test_sandbox::TestSandbox;

#[test]
fn stack_owner_status_script_cases() {
    let root = env!("CARGO_MANIFEST_DIR");
    let sandbox = TestSandbox::new();
    let status = sandbox
        .command("/bin/bash")
        .env("PATH", sandbox.path_env())
        .arg(format!("{root}/scripts/test-stack-owner-status.sh"))
        .current_dir(root)
        .status()
        .expect("run scripts/test-stack-owner-status.sh");
    assert!(
        status.success(),
        "scripts/test-stack-owner-status.sh failed"
    );
}
