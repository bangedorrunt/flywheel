# Sourced by scripts/verify-mutations.sh.
# bd-k56p6: a project path, a bare slug and a flywheel-<slug> label must all
# name the same dispatcher records and the same retired marker.

CARGO_ARGS=(--bin flywheel)
TEST_FILTER=(a_project_path_slug_and_label_name_the_same_dispatchers)

mutation "K1 dispatcher lookup compares raw project strings" \
    file=src/doorbell.rs \
    expect=a_project_path_slug_and_label_name_the_same_dispatchers \
    find=$'            .is_none_or(|stored| project_key(stored) != project_key(project))\n        {\n            continue;\n        }\n        out.push((ws.to_string(), state.pid));' \
    replace=$'            .is_none_or(|stored| stored != project)\n        {\n            continue;\n        }\n        out.push((ws.to_string(), state.pid));'
