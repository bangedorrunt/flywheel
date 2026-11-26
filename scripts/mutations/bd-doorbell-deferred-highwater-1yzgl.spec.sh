# Sourced by scripts/verify-mutations.sh.
# bd-doorbell-deferred-highwater-1yzgl: a deferred wake drops only when the
# toron PULL cursor passed the mail.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    a_deferred_mail_is_consumed_only_by_the_pull_cursor
    a_fetch_highwater_never_drops_an_unpulled_deferral
    the_handoff_row_keeps_the_rumor_id
    boot_refold_keeps_an_unpulled_deferral_with_its_mail_ref
    a_floored_send_stamp_meets_the_pull_cursor_second
)

mutation "M1  feed the doorbell fetch high-water at ring time" \
    file=src/doorbell.rs \
    expect=a_fetch_highwater_never_drops_an_unpulled_deferral \
    find='                    let verb = v.get("verb").and_then(|e| e.as_str()).map(str::to_string);
                    let answer = cursor(pin);' \
    replace='                    let verb = v.get("verb").and_then(|e| e.as_str()).map(str::to_string);
                    let answer = Some(crate::doorbell::PullCursor { cursor_us: 99, cursor_ids: Vec::new() });'

mutation "M2  stamp the journal at take time" \
    file=src/doorbell.rs \
    expect=boot_refold_keeps_an_unpulled_deferral_with_its_mail_ref \
    find='    let mut executed = mail.to_json();' \
    replace='    let mut executed = serde_json::json!({ "created_us": 1_700_000_000_000_000i64, "id": "" });'

mutation "M3  drop the rumor id from the handoff row" \
    file=src/doorbell.rs \
    expect=the_handoff_row_keeps_the_rumor_id \
    find='"id": mail.id,' \
    replace='"id": "",'

mutation "M5  the send stamp is not floored to the rumor second" \
    file=src/cmd/crew.rs \
    expect=a_floored_send_stamp_meets_the_pull_cursor_second \
    find='    let second = crate::doorbell::now_micros() / 1_000_000 * 1_000_000;' \
    replace='    let second = crate::doorbell::now_micros();'

mutation "M4  an unanswered cursor counts as consumed" \
    file=src/doorbell.rs \
    expect=a_deferred_mail_is_consumed_only_by_the_pull_cursor \
    find='        return false;
    };
    created_us < cursor.cursor_us' \
    replace='        return true;
    };
    created_us < cursor.cursor_us'
