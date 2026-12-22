use fw_core::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn the_proposal_example_parses_and_checks() {
    let plan = parse(include_str!("lease.weave")).unwrap();
    assert_eq!(plan.name.as_deref(), Some("lease-primitive"));
    assert_eq!(
        plan.default_verify.as_deref(),
        Some("cargo test --workspace")
    );
    let ids: Vec<&str> = plan.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["store", "cli", "caller", "docs"]);
    let build = plan.roles.iter().find(|r| r.name == "build").unwrap();
    assert_eq!(
        build.rungs,
        ["pi deepseek-v4.1-flash", "pi glm-5.3", "claude sonnet-5.5"]
    );
    assert_eq!(plan.top_tier(), 2);
    assert_eq!(plan.roles.len(), 4);
    let [store, cli, caller, docs] = plan.tasks.as_slice() else {
        panic!()
    };
    assert_eq!(store.gives, ["lease_api"]);
    assert_eq!(
        store.verify.as_deref(),
        Some("cargo test -p toron-core lease")
    );
    assert_eq!(cli.verify.as_deref(), Some("cargo test --workspace"));
    assert_eq!(cli.needs, ["lease_api"]);
    assert_eq!(caller.review, Review::Always);
    assert_eq!(caller.touches, ["flywheel/src/lease.rs"]);
    assert_eq!(docs.after, ["cli", "caller"]);
    assert_eq!((docs.budget, docs.returns.as_deref()), (1, Some("summary")));
    assert_eq!((docs.size, store.size), (Some(40), None));
    assert_eq!(docs.stage, 1);
    check(&plan).unwrap();
}

#[test]
fn the_checker_refuses_each_kind_of_bad_plan() {
    let refused = |src: &str| check(&parse(src).unwrap()).unwrap_err();
    assert!(matches!(
        refused(
            "default verify \"t\"\ntask a gives x needs y touches a\ntask b gives y needs x touches b\n"
        ),
        PlanError::Cycle(_)
    ));
    assert!(matches!(
        refused("default verify \"t\"\ntask a after b touches a\ntask b after a touches b\n"),
        PlanError::Cycle(_)
    ));
    assert!(matches!(
        refused("task a needs ghost touches a verify \"t\"\n"),
        PlanError::NoOwner { .. }
    ));
    assert!(matches!(
        refused("default verify \"t\"\ntask a gives x touches a\ntask b gives x touches b\n"),
        PlanError::TwoOwners(_)
    ));
    assert_eq!(
        refused("task a touches a\n"),
        PlanError::NoVerify("a".into())
    );
    assert_eq!(
        refused("task a verify \"t\"\n"),
        PlanError::NoTouches("a".into())
    );
    assert_eq!(
        refused("task a touches a verify \"t\" budget 0\n"),
        PlanError::NoBudget("a".into())
    );
    assert!(matches!(
        refused("task a after z touches a verify \"t\"\n"),
        PlanError::UnknownTask { .. }
    ));
    assert!(matches!(
        refused("task a touches a verify t\ntask a touches b verify t\n"),
        PlanError::DuplicateTask(_)
    ));
}

#[test]
fn parse_errors_name_the_line() {
    assert_eq!(parse("plan p\nbogus line\n").unwrap_err().line, 2);
    assert_eq!(parse("task a review sometimes\n").unwrap_err().line, 1);
    assert_eq!(parse("stage x\n").unwrap_err().line, 1);
    assert_eq!(parse("task\n").unwrap_err().line, 1);
    assert_eq!(parse("task a budget many\n").unwrap_err().line, 1);
    assert_eq!(parse("task a size big\n").unwrap_err().line, 1);
}

/// Raw plans of up to 6 tasks over 4 contracts; `acyclic` only lets edges
/// point backwards.
fn plans(acyclic: bool) -> impl Strategy<Value = Plan> {
    (1usize..7).prop_flat_map(move |n| {
        prop::collection::vec(
            (
                prop::collection::vec(0u8..4, 0..2),
                prop::collection::vec(0u8..4, 0..3),
                prop::collection::vec(0usize..7, 0..3),
                0u8..3,
                any::<bool>(),
                any::<bool>(),
            ),
            n,
        )
        .prop_map(move |raw| {
            let mut tasks: Vec<TaskSpec> = raw
                .into_iter()
                .enumerate()
                .map(
                    |(i, (gives, needs, after, budget, verify, touches))| TaskSpec {
                        id: format!("t{i}"),
                        gives: gives.iter().map(|c| format!("c{c}")).collect(),
                        needs: needs.iter().map(|c| format!("c{c}")).collect(),
                        after: after
                            .iter()
                            .filter(|a| !acyclic || **a < i)
                            .map(|a| format!("t{}", a % n))
                            .collect(),
                        touches: if touches || acyclic {
                            vec![format!("p{i}")]
                        } else {
                            vec![]
                        },
                        verify: (verify || acyclic).then(|| "cargo test".into()),
                        budget: if acyclic { budget + 1 } else { budget },
                        ..TaskSpec::default()
                    },
                )
                .collect();
            if acyclic {
                let mut owner: BTreeMap<String, usize> = BTreeMap::new();
                for (i, t) in tasks.iter_mut().enumerate() {
                    t.gives
                        .retain(|c| *owner.entry(c.clone()).or_insert(i) == i);
                    t.gives.dedup();
                }
                for (i, t) in tasks.iter_mut().enumerate() {
                    t.needs.retain(|c| owner.get(c).is_some_and(|o| *o <= i));
                }
            }
            Plan {
                tasks,
                ..Plan::default()
            }
        })
    })
}

/// Independent oracle for the checker: brute-force reachability.
fn oracle(plan: &Plan) -> bool {
    let ids: BTreeSet<&str> = plan.tasks.iter().map(|t| t.id.as_str()).collect();
    if ids.len() != plan.tasks.len()
        || plan
            .tasks
            .iter()
            .any(|t| t.budget == 0 || t.verify.is_none() || t.touches.is_empty())
    {
        return false;
    }
    let mut owners: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in &plan.tasks {
        for c in &t.gives {
            owners.entry(c).or_default().insert(&t.id);
        }
    }
    if owners.values().any(|o| o.len() > 1) {
        return false;
    }
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for t in &plan.tasks {
        let e = adj.entry(&t.id).or_default();
        for a in &t.after {
            if !ids.contains(a.as_str()) {
                return false;
            }
            e.insert(a);
        }
        for c in &t.needs {
            let Some(o) = owners.get(c.as_str()) else {
                return false;
            };
            let o = *o.iter().next().unwrap();
            if o != t.id {
                e.insert(o);
            }
        }
    }
    ids.iter().all(|start| {
        let mut stack: Vec<&str> = adj[start].iter().copied().collect();
        let mut seen = BTreeSet::new();
        while let Some(n) = stack.pop() {
            if n == *start {
                return false;
            }
            if seen.insert(n) {
                stack.extend(adj[n].iter().copied());
            }
        }
        true
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    /// The checker accepts exactly the plans the brute-force oracle accepts.
    #[test]
    fn checker_matches_oracle(plan in prop_oneof![plans(false), plans(true)]) {
        prop_assert_eq!(check(&plan).is_ok(), oracle(&plan), "{:?}", check(&plan));
    }
}
