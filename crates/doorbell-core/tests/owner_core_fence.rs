// governed-by: ADR-0012
//! Fence: the owner core imports no runtime. It reads no clock, environment,
//! file or process, and names no async runtime, effect carrier or toron type.
//! Comments may name what is forbidden; code may not.

mod owner_core_fence {

    const CORE: &str = include_str!("../src/owner_core.rs");

    const BANNED: &[&str] = &[
        "tokio",
        "elm_effect",
        "toron",
        "std::time",
        "std::env",
        "std::fs",
        "std::process",
        "std::thread",
        "std::net",
        "SystemTime",
        "Instant",
        "std::io",
    ];

    fn code_lines(src: &str) -> impl Iterator<Item = (usize, &str)> {
        src.lines()
            .enumerate()
            .map(|(i, l)| (i + 1, l.split("//").next().unwrap_or("")))
    }

    fn offenders(src: &str) -> Vec<(usize, &'static str)> {
        code_lines(src)
            .flat_map(|(n, line)| {
                BANNED
                    .iter()
                    .filter(move |b| line.contains(**b))
                    .map(move |b| (n, *b))
            })
            .collect()
    }

    #[test]
    fn the_core_names_no_runtime_clock_env_fs_or_process() {
        assert!(
            code_lines(CORE).any(|(_, l)| l.trim_start().starts_with("use std::collections")),
            "fence must see the use lines"
        );
        let found = offenders(CORE);
        assert!(
            found.is_empty(),
            "owner_core.rs names banned items: {found:?}"
        );
    }

    #[test]
    fn the_fence_finds_each_kind_of_offender() {
        for line in [
            "use tokio::sync::mpsc;",
            "use elm_effect::Program;",
            "use toron_core::kernel::Program;",
            "let t = std::time::SystemTime::now();",
            "let v = std::env::var(\"HOME\");",
            "let s = std::fs::read_to_string(p);",
            "let c = std::process::Command::new(x);",
            "let t = std::time::Instant::now();",
        ] {
            assert!(!offenders(line).is_empty(), "fence missed: {line}");
        }
    }

    #[test]
    fn the_fence_ignores_comments() {
        assert!(offenders("// tokio and std::fs are named here\n/// toron too").is_empty());
    }
}
