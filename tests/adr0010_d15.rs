//! ADR-0010 D15: ask-user-authority; worker never self-answers.
//! Policy text in templates (peer-aware + ce-execute + ce-review bodies);
//! closes through D6 (OPEN DECISIONS) and the existing tick LoudMiss.
//! Test names: adr0010_d15_* — filtered by `mbx +nightly-aarch64-apple-darwin test adr0010_d15`.

const TPL: &str = include_str!("../integrations/peer-aware.md.tpl");
const STAGES: &str = include_str!("../src/stages.rs");
const WORKSPACE: &str = include_str!("../src/workspace.rs");

#[test]
fn adr0010_d15_worker_never_self_answers() {
    assert!(
        TPL.contains("Never answer a question meant for the user")
            && TPL.contains("mail the captain with your recommendation"),
        "peer-aware template must keep the never-self-answer rule"
    );
    let hits = STAGES.matches("ask-user").count();
    assert!(
        hits >= 2,
        "ce-execute + ce-review bodies must carry ask-user policy, found {hits}"
    );
}

#[test]
fn adr0010_d15_self_close_stays_loudmiss() {
    assert!(
        WORKSPACE.contains("HumanDecision for unknown corr"),
        "tick must LoudMiss answers to unknown corrs"
    );
}
