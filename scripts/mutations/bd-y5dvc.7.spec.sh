# Sourced by scripts/verify-mutations.sh. bd-y5dvc.7 (FC2).
# Both mutations hit the production sort helpers, not the test fixtures.

CARGO_ARGS=(-p flywheel --bin flywheel)
TEST_FILTER=(
    same_stamp_manifests_order_by_stable_id
    same_second_channel_views_order_by_event_id
)

# Manifests with the same stamp must still order by stable id.
mutation "FC2-R1  manifest tie-break removed" \
    file=src/coalition.rs \
    expect=same_stamp_manifests_order_by_stable_id \
    find='        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))' \
    replace='        a.created_at
            .cmp(&b.created_at)'

# NIP-01: lowest event id wins a same-second replaceable-event tie.
mutation "FC2-R2  channel tie-break picks the highest id" \
    file=src/coalition.rs \
    expect=same_second_channel_views_order_by_event_id \
    find='        b.created_at_secs
            .cmp(&a.created_at_secs)
            .then_with(|| a.id.cmp(&b.id))' \
    replace='        b.created_at_secs
            .cmp(&a.created_at_secs)
            .then_with(|| b.id.cmp(&a.id))'
