//! `flywheel backend` subcommand types (split from `main.rs`, bd-qbi8).

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::config::Config;
use crate::output::print_json;

/// `flywheel backend` subcommands (ADR-0002 R0.10) — discovery + selection of
/// the pluggable multiplexer/mail backends. clig.dev-disciplined: stdout=data,
/// --json on reads, exit 0/1/2.
#[derive(Subcommand)]
pub(crate) enum BackendCmd {
    /// List compiled-in backends (name, kind, ready|stub, active, feature)
    List,
    /// Show the active multiplexer + mail + config source + health
    Status,
    /// Print the versioned rex API schema contract (adopted + candidate methods)
    Schema,
}

/// The rex contract is OWNED by toron-plane. This command is a view, never a
/// second copy: a new rex method lands in `rex_schema.rs`, and this JSON is
/// the diffable surface operators and agents can inspect after a server
/// upgrade.
fn rex_schema_contract() -> Value {
    toron_plane::backend::rex_schema::contract_json()
}

/// `flywheel backend` — discovery + selection of the pluggable backends
/// (ADR-0002 R0.10). The `list` subcommand enumerates compiled-in backends
/// (name/kind/ready|stub/active/compiled), `status` shows the active pair +
/// config source + health, and `default` persists a backend to config.toml
/// `[backend]` (env/flag still override at runtime).
///
/// governed-by: ADR-0002 (bd-cli-backend-subcommand)
pub(crate) fn cmd_backend(cfg: &Config, cmd: &BackendCmd) -> Result<()> {
    match cmd {
        BackendCmd::List => {
            let active_mux = crate::backend::resolve_backend_name(cfg);
            let active_mail = crate::backend::resolve_mail_name(cfg);
            let compiled = crate::backend::compiled_backends();
            let configured = crate::backend::PlaneChoice::parse(&active_mux);
            let resolved = crate::backend::resolve_plane(cfg);
            let mut rows: Vec<Value> = Vec::new();
            // Both planes live in toron-core and are always ready; `auto` is a
            // name, not a third backend.
            for name in ["auto", "rex", "hc", "superlogical"] {
                rows.push(json!({
                    "name": name,
                    "kind": "multiplexer",
                    "status": "ready",
                    "active": configured.as_str() == name,
                    "compiled_feature": compiled.contains(&name),
                }));
            }
            {
                let (name, stub) = ("toron", false);
                rows.push(json!({
                    "name": name,
                    "kind": "mail",
                    "status": if stub { "stub" } else { "ready" },
                    "active": active_mail == name,
                    "compiled_feature": compiled.contains(&name),
                }));
            }
            print_json(&json!({
                "backends": rows,
                "resolved": {
                    "configured": resolved.configured.as_str(),
                    "plane": resolved.plane.name(),
                    "rex_reachable": resolved.rex_reachable,
                    "fallback": resolved.is_fallback(),
                    "reason": resolved.reason,
                },
            }));
        }
        BackendCmd::Status => {
            let mux = crate::backend::resolve_backend_name(cfg);
            let mail = crate::backend::resolve_mail_name(cfg);
            let mux_source = if std::env::var_os("FLYWHEEL_BACKEND").is_some_and(|v| !v.is_empty())
            {
                "env"
            } else if toron_core::config::stack::current().plane.is_some() {
                "stack.toml"
            } else {
                "default"
            };
            let mail_source = if std::env::var_os("FLYWHEEL_MAIL").is_some_and(|v| !v.is_empty()) {
                "env"
            } else {
                "default"
            };
            let mux_health = crate::backend::multiplexer_backend(cfg)
                .map(|b| b.agent_list().is_ok())
                .unwrap_or(false);
            let mail_health = crate::backend::mail_backend(cfg)
                .and_then(|m| {
                    crate::backend::run_mail(m.health())
                        .map(|_| true)
                        .map_err(Into::into)
                })
                .unwrap_or(false);
            print_json(&json!({
                "multiplexer": {"name": mux, "source": mux_source, "healthy": mux_health},
                "mail": {"name": mail, "source": mail_source, "healthy": mail_health},
            }));
        }
        BackendCmd::Schema => {
            print_json(&rex_schema_contract());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::rex_schema_contract;

    #[test]
    fn schema_view_is_machine_readable_and_names_both_states() {
        let value = rex_schema_contract();
        assert_eq!(value["tested_revision"], 39);
        let rows = value["methods"].as_array().expect("methods array");
        assert!(
            rows.iter()
                .any(|row| row["name"] == "target.resolve" && row["state"] == "adopted"),
            "the adopted block resolver is in the view"
        );
        assert!(
            rows.iter()
                .any(|row| row["name"] == "data.connect" && row["state"] == "candidate"),
            "unwired candidates stay visible, not hidden"
        );
    }
}
