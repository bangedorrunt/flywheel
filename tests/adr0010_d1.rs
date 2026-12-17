// governed-by: ADR-0010 D1 (bd-w98c) — Wave A.1 gate.
//! Wake payload is toron mail. Re-rings are toron serve's (ADR-0049);
//! this file pins the handler duty.

const TPL: &str = include_str!("../integrations/peer-aware.md.tpl");

/// D1 handler duty: read with the toron `next` tool, accept with `ack`
/// (the CLI as the fallback); the task-id and BEAD line rules ride the prime.
#[test]
fn adr0010_d1_template_ack_duty_present() {
    assert!(
        TPL.contains("Call next.") && TPL.contains("--project {project} --as {mail_identity}"),
        "D1 (bd-w98c): template must teach the next pull on a wake"
    );
    assert!(
        TPL.contains("accept it with ack"),
        "D1 (bd-w98c): template must teach ack (ack is the handling fact)"
    );
    assert!(
        TPL.contains("The TASK-ID is routing only") && TPL.contains("BEAD line"),
        "D1 (bd-w98c): template must preserve the TASK-ID and BEAD line rules"
    );
}
