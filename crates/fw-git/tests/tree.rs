//! The one tree on real temporary git repos: edit programs, compose, the
//! group gate with real cargo, blame, advance and probe, and the reader.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fw_git::gate::{Exec, TestCounter};
use fw_git::program::{Edit, Fit, apply, misfits, outside_claim, parse};
use fw_git::reader::Reader;
use fw_git::slots::Repo;
use fw_git::tree::{Advance, Checks, Outcome, Red, Submission, Tree, failing_tests, locations};
use fw_git::{Error, MAIN, rev};
use tempfile::TempDir;

const LIB: &str = "pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn mul(a: i32, b: i32) -> i32 {
    a * b
}

pub fn neg(a: i32) -> i32 {
    -a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(2, 2), 4);
    }
}
";

fn sh(dir: &Path, cmd: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{cmd}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(dir: &Path, file: &str, text: &str) {
    let p = dir.join(file);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// A one-crate cargo repo `demo` and a tree over it with real cargo checks.
fn setup() -> (TempDir, PathBuf, Tree) {
    setup_with(
        "cargo fmt --all",
        "cargo clippy -q --all-targets -- -D warnings",
    )
}

fn setup_with(format: &str, lint: &str) -> (TempDir, PathBuf, Tree) {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("demo");
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    write(&repo, ".gitignore", "target/\n");
    write(&repo, "src/lib.rs", LIB);
    sh(
        &repo,
        "git init -q -b main && git config user.name t && git config user.email t@t \
         && git config commit.gpgsign false && git add -A && git commit -q -m init",
    );
    let checks = Checks {
        format: format.into(),
        lint: lint.into(),
        test: "cargo test -q".into(),
        tests: TestCounter::cargo(),
        exec: Exec {
            timeout: Duration::from_secs(300),
            env: vec![(
                "CARGO_TARGET_DIR".into(),
                tmp.path().join("target").display().to_string(),
            )],
            log: None,
            cancel: None,
        },
    };
    let repos = vec![Repo {
        name: "demo".into(),
        path: repo.clone(),
    }];
    let tree = Tree::open(&tmp.path().join("tree"), repos, checks).unwrap();
    (tmp, repo, tree)
}

fn edit(path: &str, old: &str, new: &str) -> Edit {
    Edit {
        path: path.into(),
        old: Some(old.into()),
        new: new.into(),
    }
}

fn sub<'a>(crew: &'a str, edits: &'a [Edit]) -> Submission<'a> {
    Submission {
        crew,
        id: crew,
        edits,
    }
}

#[test]
fn parses_text_and_json_programs() {
    let text = "@@ src/a.rs\n<<<<\nold one\n====\nnew one\nand two\n>>>>\n\n<<<<\nx\n====\n>>>>\n\
                @@ src/b.rs new\nfn b() {}\n";
    let want = vec![
        edit("src/a.rs", "old one", "new one\nand two"),
        edit("src/a.rs", "x", ""),
        Edit {
            path: "src/b.rs".into(),
            old: None,
            new: "fn b() {}\n".into(),
        },
    ];
    assert_eq!(parse(text).unwrap(), want);
    let json = r#"[{"path":"src/a.rs","old":"old one","new":"new one\nand two"},
        {"path":"src/a.rs","old":"x","new":""},{"path":"src/b.rs","new":"fn b() {}\n"}]"#;
    assert_eq!(parse(json).unwrap(), want);
    assert_eq!(parse(&format!("{{\"edits\": {json}}}")).unwrap(), want);
    let errs = parse("hi\n@@ a.rs\n<<<<\nx\n====\ny\n@@ b.rs\nloose\n").unwrap_err();
    assert_eq!(errs.len(), 3, "{errs:?}");
    assert!(errs[1].contains("not closed") && errs[2].contains("outside a block"));
    assert_eq!(parse("").unwrap_err(), vec!["no edits found".to_owned()]);
    assert!(parse("[{\"path\": 1}]").unwrap_err()[0].starts_with("bad JSON"));
}

#[test]
fn applies_what_fits_and_points_at_the_nearest_text() {
    let tmp = TempDir::new().unwrap();
    write(tmp.path(), "src/lib.rs", LIB);
    let edits = vec![
        edit("src/lib.rs", "    a * b", "    b * a"),
        edit("src/lib.rs", "a: i32", "x"),
        edit("src/lib.rs", "pub fn sub(a: i32, b: i32) -> i32 {", "y"),
        edit(
            "src/lib.rs",
            "fn adds() {\nassert_eq!(add(2, 2), 4);",
            "fn adds() {",
        ),
        Edit {
            path: "src/new.rs".into(),
            old: None,
            new: "pub fn n() {}\n".into(),
        },
        edit("../escape.rs", "a", "b"),
    ];
    let fits = apply(tmp.path(), &edits).unwrap();
    assert_eq!(fits[0], Fit::Fits);
    assert_eq!(fits[1], Fit::Ambiguous(3));
    let Fit::Missing {
        nearest: Some(near),
    } = &fits[2]
    else {
        panic!("{:?}", fits[2]);
    };
    assert!(near.contains("(a: i32, b: i32) -> i32 {"), "{near}");
    assert_eq!(fits[3], Fit::Fits, "indentation is not part of the match");
    assert_eq!(fits[4], Fit::Fits);
    assert_eq!(fits[5], Fit::BadPath);
    let lib = fs::read_to_string(tmp.path().join("src/lib.rs")).unwrap();
    assert!(lib.contains("    b * a\n") && lib.contains("\nfn adds() {\n    }\n"));
    assert!(
        lib.contains("a: i32, b: i32"),
        "the ambiguous edit stays out"
    );
    assert!(tmp.path().join("src/new.rs").exists());
    assert!(!tmp.path().parent().unwrap().join("escape.rs").exists());
    let said = misfits(&edits, &fits);
    assert!(said.contains("occurs 3 times") && said.contains("Nearest now:"));
    assert!(said.contains("../escape.rs: not a path"));
    let claim = ["src/*.rs".to_owned(), "tests/**".to_owned()];
    assert_eq!(
        outside_claim(&edits, &claim),
        vec!["../escape.rs".to_owned()]
    );
    let deep = [edit("src/a/b.rs", "x", "y"), edit("tests/a/b.rs", "x", "y")];
    assert_eq!(outside_claim(&deep, &claim), vec!["src/a/b.rs".to_owned()]);
}

#[test]
fn three_crews_land_as_one_group_and_the_reader_follows() {
    let (tmp, repo, tree) = setup();
    let reader = Reader::open(&tmp.path().join("reader"), tree_repos(&repo)).unwrap();
    let lib = reader.path().join("src/lib.rs");
    assert_eq!(fs::metadata(&lib).unwrap().permissions().mode() & 0o222, 0);
    assert_eq!(
        fs::metadata(reader.path()).unwrap().permissions().mode() & 0o222,
        0
    );
    let fw = reader.path().join(".fw");
    assert_ne!(fs::metadata(&fw).unwrap().permissions().mode() & 0o200, 0);
    fs::write(fw.join("brief.md"), "brief").unwrap();

    let a = [
        edit("src/lib.rs", "    a + b", "    b + a"),
        edit(
            "src/lib.rs",
            "    use super::*;",
            "    use super::*;\n\n    #[test]\n    fn adds_both_ways() {\n        assert_eq!(add(1, 2), add(2, 1));\n    }",
        ),
    ];
    let b = [edit("src/lib.rs", "    a * b", "    b * a")];
    let c = [
        Edit {
            path: "src/extra.rs".into(),
            old: None,
            new: "pub fn one() -> i32 { 1 }\n".into(),
        },
        edit(
            "src/lib.rs",
            "pub fn neg(a: i32) -> i32 {",
            "pub mod extra;\n\npub fn neg(a: i32) -> i32 {",
        ),
    ];
    let base = rev(&repo, MAIN).unwrap();
    let group = tree
        .compose(MAIN, &[sub("a", &a), sub("b", &b), sub("c", &c)])
        .unwrap();
    assert_eq!(group.base, base);
    let commits: Vec<(&str, &str)> = group.commits().collect();
    assert_eq!(commits.len(), 3, "{:?}", group.outcomes);
    assert_eq!(commits[2].1, group.head);
    let wt = tree.path();
    let log = sh(&wt, &format!("git log --format='%an %cn %s' {base}..HEAD"));
    assert_eq!(log, "c c c\nb b b\na a a");
    let extra = fs::read_to_string(wt.join("src/extra.rs")).unwrap();
    assert_eq!(
        extra, "pub fn one() -> i32 {\n    1\n}\n",
        "formatted in compose"
    );

    assert_eq!(tree.gate(&group).unwrap(), None);
    let Advance::Landed(landing) = tree.advance(&group.base, &group.head, 7).unwrap() else {
        panic!("main moved");
    };
    assert_eq!(rev(&repo, MAIN).unwrap(), landing);
    assert_eq!(rev(&repo, "main^1").unwrap(), base);
    assert_eq!(rev(&repo, "main^2").unwrap(), group.head);
    assert_eq!(tree.probe(MAIN).unwrap(), Some(7));
    assert_eq!(tree.probe(&base).unwrap(), None);
    assert_eq!(
        tree.advance(&group.base, &group.head, 8).unwrap(),
        Advance::Moved(landing),
        "a stale base never moves main"
    );
    assert_eq!(tree.probe(MAIN).unwrap(), Some(7));

    // A stray file in the reader goes at the refresh; .fw stays.
    fs::set_permissions(reader.path(), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(reader.path().join("stray.txt"), "x").unwrap();
    reader.refresh().unwrap();
    assert!(!reader.path().join("stray.txt").exists());
    assert!(reader.path().join("src/extra.rs").exists());
    assert_eq!(
        fs::read_to_string(&lib).unwrap(),
        sh(&repo, "git show main:src/lib.rs") + "\n"
    );
    assert_eq!(fs::read_to_string(fw.join("brief.md")).unwrap(), "brief");
    assert_eq!(fs::metadata(&lib).unwrap().permissions().mode() & 0o222, 0);
    let wt_mode = fs::metadata(reader.path().join("src"))
        .unwrap()
        .permissions();
    assert_eq!(wt_mode.mode() & 0o222, 0);
}

fn tree_repos(repo: &Path) -> Vec<Repo> {
    vec![Repo {
        name: "demo".into(),
        path: repo.to_owned(),
    }]
}

#[test]
fn compose_sorts_misses_clashes_and_unparsable_programs() {
    let (_tmp, _repo, tree) = setup();
    let x = [edit("src/lib.rs", "    a + b", "    a - b")];
    let y = [edit("src/lib.rs", "    a + b", "    a + b + 0")];
    let z = [
        edit("src/lib.rs", "    a * b", "    a * b * 1"),
        edit("src/lib.rs", "    a / b", "    b"),
    ];
    let w = [edit("src/lib.rs", "    -a", "    -a +")];
    let group = tree
        .compose(
            MAIN,
            &[sub("x", &x), sub("y", &y), sub("z", &z), sub("w", &w)],
        )
        .unwrap();
    let o = &group.outcomes;
    assert!(matches!(o[0].1, Outcome::Committed(_)));
    assert_eq!(o[1].1, Outcome::Clashed, "fits main, not after x");
    let Outcome::Missed(fits) = &o[2].1 else {
        panic!("{:?}", o[2]);
    };
    assert_eq!(fits[0], Fit::Fits);
    assert!(matches!(fits[1], Fit::Missing { nearest: Some(_) }));
    assert!(matches!(o[3].1, Outcome::Unformatted(_)), "{:?}", o[3]);
    assert_eq!(group.head, group.commits().next().unwrap().1);
    assert_eq!(sh(&tree.path(), "git status --porcelain"), "");

    let drop_test = [edit(
        "src/lib.rs",
        "    #[test]\n    fn adds() {\n        assert_eq!(add(2, 2), 4);\n    }",
        "",
    )];
    let group = tree
        .compose(MAIN, &[sub("x", &x), sub("d", &drop_test)])
        .unwrap();
    let Some(Red::TestsRemoved(who)) = tree.gate(&group).unwrap() else {
        panic!("removing a test is red");
    };
    assert_eq!(who, vec![("d".to_owned(), vec!["src/lib.rs".to_owned()])]);
}

#[test]
fn blame_names_the_crew_behind_a_compile_error_or_a_red_test() {
    let (_tmp, _repo, tree) = setup();
    let good = [edit("src/lib.rs", "    a * b", "    b * a")];
    let bad = [edit("src/lib.rs", "    -a", "    -a + nowhere")];
    let group = tree
        .compose(MAIN, &[sub("good", &good), sub("bad", &bad)])
        .unwrap();
    let Some(Red::Lint(out)) = tree.gate(&group).unwrap() else {
        panic!("a compile error is red at lint");
    };
    let at = locations(&out.text);
    assert!(!at.is_empty() && at.iter().all(|l| *l == ("src/lib.rs".to_owned(), 10)));
    assert_eq!(
        tree.blame(&out.text, &group).unwrap(),
        vec!["bad".to_owned()]
    );

    let red = [edit(
        "src/lib.rs",
        "    use super::*;",
        "    use super::*;\n\n    #[test]\n    fn negates() {\n        assert_eq!(neg(1), 1);\n    }",
    )];
    let group = tree
        .compose(MAIN, &[sub("good", &good), sub("red", &red)])
        .unwrap();
    let Some(Red::Tests(out)) = tree.gate(&group).unwrap() else {
        panic!("a failing test is red");
    };
    assert_eq!(failing_tests(&out.text), vec!["tests::negates".to_owned()]);
    assert_eq!(
        tree.blame(&out.text, &group).unwrap(),
        vec!["red".to_owned()]
    );
    assert!(!tree.rerun_alone("tests::negates").unwrap());

    // An error on a line main already had: nobody in the group is named.
    let sig = [edit(
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 {",
        "pub fn add(a: i32) -> i32 {",
    )];
    let group = tree
        .compose(MAIN, &[sub("good", &good), sub("sig", &sig)])
        .unwrap();
    let Some(Red::Lint(out)) = tree.gate(&group).unwrap() else {
        panic!("a compile error is red at lint");
    };
    assert!(!locations(&out.text).is_empty());
    assert_eq!(tree.blame(&out.text, &group).unwrap(), Vec::<String>::new());
}

#[test]
fn a_test_red_in_the_group_can_pass_alone() {
    let (_tmp, _repo, tree) = setup();
    let alone = [edit(
        "src/lib.rs",
        "    use super::*;",
        "    use super::*;\n\n    #[test]\n    fn only_alone() {\n        assert!(std::env::args().any(|a| a == \"--exact\"));\n    }",
    )];
    let group = tree.compose(MAIN, &[sub("alone", &alone)]).unwrap();
    let Some(Red::Tests(out)) = tree.gate(&group).unwrap() else {
        panic!("red with the others");
    };
    assert_eq!(
        failing_tests(&out.text),
        vec!["tests::only_alone".to_owned()]
    );
    assert!(tree.rerun_alone("tests::only_alone").unwrap());
    assert!(
        !tree.rerun_alone("tests::no_such_test").unwrap(),
        "zero tests run"
    );
    let run = tree
        .command("cargo test -q 2>&1 | grep -c only_alone")
        .unwrap();
    assert!(run.summary.ok() && run.text.trim() != "0", "{}", run.text);
}

/// After a landing, the tests each crew's own commits add or change, and a
/// task's verify run on main as it is now, with the names of what passed.
#[test]
fn a_crews_tests_and_a_verify_on_main_after_a_landing() {
    let (_tmp, repo, tree) = setup();
    let base = rev(&repo, MAIN).unwrap();
    let a = [edit(
        "src/lib.rs",
        "    use super::*;",
        "    use super::*;\n\n    #[test]\n    fn adds_both_ways() {\n        assert_eq!(add(1, 2), add(2, 1));\n    }",
    )];
    let b = [edit("src/lib.rs", "    a * b", "    b * a")];
    let group = tree.compose(MAIN, &[sub("a", &a), sub("b", &b)]).unwrap();
    assert!(matches!(
        tree.advance(&group.base, &group.head, 1).unwrap(),
        Advance::Landed(_)
    ));
    let names = |crew| tree.crew_tests(&base, MAIN, crew).unwrap();
    let a_tests = names("a");
    assert_eq!(a_tests.len(), 1, "{a_tests:?}");
    assert_eq!(
        a_tests["src/lib.rs"].iter().collect::<Vec<_>>(),
        ["adds_both_ways"]
    );
    assert!(names("b").is_empty());
    let run = tree.verify_at(MAIN, "cargo test").unwrap();
    assert!(run.ok(), "{run:?}");
    assert!(run.passed.iter().any(|p| p == "tests::adds_both_ways"));
    let red = tree
        .verify_at(MAIN, "echo 'test result: FAILED. 0 passed'; exit 1")
        .unwrap();
    assert_eq!(red.exit, Some(1));
    assert_eq!(
        fw_git::gate::dirty(&tree.path()).unwrap(),
        Vec::<String>::new()
    );
}

/// A gate the machine fails (a full disk at the lint, a test killed by
/// signal 9) is an infrastructure error, not a red of the group.
#[test]
fn a_gate_the_machine_fails_is_not_red() {
    let (_tmp, _repo, tree) = setup_with(
        "",
        "echo 'error: failed to write: No space left on device (os error 28)'; exit 101",
    );
    let group = tree.compose(MAIN, &[]).unwrap();
    match tree.gate(&group) {
        Err(Error::Infra(why)) => assert!(why.contains("No space left on device"), "{why}"),
        other => panic!("{other:?}"),
    }
    let (_tmp, _repo, tree) = setup_with("", "true");
    match tree.verify_at(MAIN, "sh -c 'kill -9 $$'") {
        Err(Error::Infra(why)) => assert!(why.contains("signal 9"), "{why}"),
        other => panic!("{other:?}"),
    }
}
