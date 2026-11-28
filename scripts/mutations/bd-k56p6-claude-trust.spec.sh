# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: spawning a claude seat into an untrusted project dir must refuse
# before the trust dialog can stall the seat and leave an empty state dir.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(claude_)

mutation "M1 claude ancestor trust ignored" \
    file=src/cmd/spawn.rs \
    expect=claude_trust_walks_ancestors_and_refuses_clearly \
    find='            if accepted {' \
    replace='            if false {'

mutation "M2 claude config dir ignored" \
    file=src/cmd/spawn.rs \
    expect=claude_config_dir_overrides_home \
    find='        Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir).join(".claude.json"),' \
    replace='        Some(_dir) => home.unwrap_or_default().join(".claude.json"),'
