# Sourced by scripts/verify-mutations.sh.
# bd-fwt8r / bd-doorbell-deferred-highwater-1yzgl: a deferred ring is dropped
# only when the recipient's toron PULL cursor passed the mail. Both R1/R2
# restore a spurious ring; R3 feeds a bogus full cursor.
# Test-Change: already_pulled_decision_table — the decision is now a set rule on
# (created_us, id), not a scalar watermark comparison; the test names the rule
# the production path uses.
# Test-Change: a_stale_deferral_is_dropped_and_journaled — the handoff now carries
# a mail reference, so the stale-row fixture uses append_deferred_wake_with_mail.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(a_deferred_mail_is_consumed_only_by_the_pull_cursor a_pulled_deferral_is_dropped_and_journaled a_same_second_foreign_cursor_id_still_rings)

mutation "R3  the host feeds a bogus full cursor at ring time" \
    file=src/doorbell_host.rs \
    expect=a_same_second_foreign_cursor_id_still_rings \
    find='                    std::iter::once(self.workspace.clone()),
                    &|pin| {
                        hosted
                            .contains(pin)
                            .then(|| self.read_toron_pull_cursor(pin))
                            .flatten()
                    },
                ) {' \
    replace='                    std::iter::once(self.workspace.clone()),
                    &|_pin| Some(crate::doorbell::PullCursor { cursor_us: i64::MAX, cursor_ids: Vec::new() }),
                ) {'

mutation "R1  the pull-cursor comparison is ignored" \
    file=src/doorbell.rs \
    expect=a_deferred_mail_is_consumed_only_by_the_pull_cursor \
    find='    created_us < cursor.cursor_us' \
    replace='    false && created_us < cursor.cursor_us'

mutation "R2  a behind cursor is treated as pulled" \
    file=src/doorbell.rs \
    expect=a_deferred_mail_is_consumed_only_by_the_pull_cursor \
    find='    created_us < cursor.cursor_us' \
    replace='    created_us <= cursor.cursor_us'
