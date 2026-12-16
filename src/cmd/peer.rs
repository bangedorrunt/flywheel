//! `flywheel peer` — structured P2P protocol directives, delivered as toron mail.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use std::process::Command;

use crate::config::Config;
use crate::output::print_json;
use crate::state::EventKind;

/// P2P multiplayer protocol directives.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeerCmd {
    /// Declare intent to work on a path/scope for a bead.
    Intent {
        #[arg(long)]
        project: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        bead: String,
        #[arg(long)]
        mins: Option<u32>,
        #[arg(long = "as")]
        r#as: Option<String>,
    },
    /// Request another peer release a path for a bead.
    RequestRelease {
        #[arg(long)]
        project: String,
        /// target peer pin
        pin: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        bead: String,
        #[arg(long)]
        urgency: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long = "as")]
        r#as: Option<String>,
    },
    /// Respond to a release request.
    ReleaseResponse {
        #[arg(long)]
        project: String,
        /// target peer pin
        pin: String,
        #[arg(long)]
        path: String,
        #[arg(long)]
        status: String,
        #[arg(long)]
        checkpoint: Option<String>,
        #[arg(long)]
        eta: Option<u32>,
        #[arg(long = "as")]
        r#as: Option<String>,
    },
    /// Request review from a peer.
    ReviewRequest {
        #[arg(long)]
        project: String,
        /// target peer pin
        pin: String,
        #[arg(long)]
        bead: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long = "as")]
        r#as: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct P2pDirective {
    pub verb: &'static str,
    pub project: String,
    pub sender: String,
    pub target_pin: Option<String>,
    pub path: String,
    pub body: Value,
}

impl P2pDirective {
    pub(crate) fn subject(&self) -> String {
        format!("p2p:{} {}", self.verb, self.path)
    }

    pub(crate) fn mail_args(&self, to: &str) -> Vec<String> {
        let body = serde_json::to_string(&self.body).unwrap_or_else(|_| "{}".to_string());
        crate::toron_argv::to_strings(crate::toron_argv::mail_send(
            &self.project,
            &self.sender,
            to,
            &self.subject(),
            &body,
            &Default::default(),
        ))
    }

    pub(crate) fn confirmation(&self, sent: bool) -> Value {
        json!({
            "verb": self.verb,
            "sent": sent,
            "project": self.project,
            "path": self.path,
            "target": self.target_pin,
        })
    }
}

fn directive_sender(cfg: &Config, r#as: Option<&str>) -> String {
    if let Some(s) = r#as.filter(|s| !s.trim().is_empty()) {
        return s.to_string();
    }
    if let Ok(s) = std::env::var("AGENT_NAME")
        && !s.trim().is_empty()
    {
        return s;
    }
    if let Some(name) = cfg
        .agent_mail
        .as_ref()
        .and_then(|m| m.name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_string();
    }
    "agent".to_string()
}

/// Crews holding or reserving a path that overlaps `path` (the toron
/// reservations are the registry of who is touching what). `sender` is never a
/// recipient of its own intent.
fn overlapping_holders(project: &str, path: &str, sender: &str) -> Vec<String> {
    let Ok(Some(mail)) = crate::mail::Mail::from_config(None) else {
        return Vec::new();
    };
    let board = mail
        .list_active(project, None, Some(path))
        .unwrap_or_default();
    board["reservations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["holder"].as_str())
        .filter(|pin| !pin.is_empty() && *pin != sender)
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn cmd_peer(cfg: &Config, cmd: &PeerCmd) -> Result<()> {
    let directive = directive_from_cmd(cfg, cmd);
    if let Some(to) = directive.target_pin.as_deref() {
        // The mail is the whole delivery: toron serve rings the recipient.
        toron_mail_send(&directive, to)?;
        crate::log(
            &directive.project,
            EventKind::Send,
            json!({
                "op": "peer",
                "verb": directive.verb,
                "to": to,
                "path": directive.path,
            }),
        );
        print_json(&directive.confirmation(true));
        return Ok(());
    }

    // Intent has no target pin: fan out to every crew holding or reserving an
    // overlapping path, and fall back to the room's captain identity. A local
    // log line alone reached nobody (bd-ncgyf).
    let mut recipients =
        overlapping_holders(&directive.project, &directive.path, &directive.sender);
    if recipients.is_empty()
        && let Some(captain) = crate::state::captain_pin(&directive.project, &directive.project)
        && captain != directive.sender
    {
        recipients.push(captain);
    }
    for to in &recipients {
        toron_mail_send(&directive, to)?;
    }
    if recipients.is_empty() {
        eprintln!(
            "peer intent: no crew holds or reserves an overlapping path and no captain is bound; nothing was sent"
        );
    }
    crate::log(
        &directive.project,
        EventKind::Send,
        json!({
            "op": "peer",
            "verb": directive.verb,
            "path": directive.path,
            "body": directive.body,
            "broadcast": true,
            "to": recipients,
        }),
    );
    print_json(&json!({
        "verb": directive.verb,
        "sent": !recipients.is_empty(),
        "project": directive.project,
        "path": directive.path,
        "to": recipients,
        "broadcast": true,
    }));
    Ok(())
}

fn directive_from_cmd(cfg: &Config, cmd: &PeerCmd) -> P2pDirective {
    match cmd {
        PeerCmd::Intent {
            project,
            path,
            scope,
            bead,
            mins,
            r#as,
        } => P2pDirective {
            verb: "intent",
            project: project.clone(),
            sender: directive_sender(cfg, r#as.as_deref()),
            target_pin: None,
            path: path.clone(),
            body: json!({
                "verb": "intent",
                "project": project,
                "path": path,
                "scope": scope,
                "bead": bead,
                "mins": mins,
            }),
        },
        PeerCmd::RequestRelease {
            project,
            pin,
            path,
            bead,
            urgency,
            reason,
            r#as,
        } => P2pDirective {
            verb: "request-release",
            project: project.clone(),
            sender: directive_sender(cfg, r#as.as_deref()),
            target_pin: Some(pin.clone()),
            path: path.clone(),
            body: json!({
                "verb": "request-release",
                "project": project,
                "path": path,
                "bead": bead,
                "urgency": urgency,
                "reason": reason,
            }),
        },
        PeerCmd::ReleaseResponse {
            project,
            pin,
            path,
            status,
            checkpoint,
            eta,
            r#as,
        } => P2pDirective {
            verb: "release-response",
            project: project.clone(),
            sender: directive_sender(cfg, r#as.as_deref()),
            target_pin: Some(pin.clone()),
            path: path.clone(),
            body: json!({
                "verb": "release-response",
                "project": project,
                "path": path,
                "status": status,
                "checkpoint": checkpoint,
                "eta": eta,
            }),
        },
        PeerCmd::ReviewRequest {
            project,
            pin,
            bead,
            commit,
            summary,
            r#as,
        } => {
            // no path in spec; use bead-derived scope token for wake/subject context.
            let path = format!("bead:{bead}");
            P2pDirective {
                verb: "review-request",
                project: project.clone(),
                sender: directive_sender(cfg, r#as.as_deref()),
                target_pin: Some(pin.clone()),
                path: path.clone(),
                body: json!({
                    "verb": "review-request",
                    "project": project,
                    "bead": bead,
                    "commit": commit,
                    "summary": summary,
                }),
            }
        }
    }
}

fn toron_mail_send(directive: &P2pDirective, to: &str) -> Result<()> {
    let args = directive.mail_args(to);
    let out = Command::new("toron")
        .args(&args)
        .output()
        .with_context(|| "run toron mail send")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "toron mail send failed for {}: {}{}",
            to,
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", stdout.trim())
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: PeerCmd,
    }

    #[test]
    fn parses_intent_request_release_release_response_and_review_request() {
        let intent = Cli::try_parse_from([
            "flywheel",
            "intent",
            "--project",
            "flywheel",
            "--path",
            "src/pane.rs",
            "--scope",
            "dispatch",
            "--bead",
            "bd-1",
            "--mins",
            "15",
            "--as",
            "BlackGorge",
        ])
        .expect("intent parses");
        match intent.cmd {
            PeerCmd::Intent {
                project,
                path,
                scope,
                bead,
                mins,
                r#as,
            } => {
                assert_eq!(project, "flywheel");
                assert_eq!(path, "src/pane.rs");
                assert_eq!(scope, "dispatch");
                assert_eq!(bead, "bd-1");
                assert_eq!(mins, Some(15));
                assert_eq!(r#as.as_deref(), Some("BlackGorge"));
            }
            other => panic!("expected Intent, got {other:?}"),
        }

        let req = Cli::try_parse_from([
            "flywheel",
            "request-release",
            "--project",
            "flywheel",
            "AmberHarbor",
            "--path",
            "src/pane.rs",
            "--bead",
            "bd-1",
            "--urgency",
            "high",
            "--reason",
            "blocked",
            "--as",
            "BlackGorge",
        ])
        .expect("request-release parses");
        match req.cmd {
            PeerCmd::RequestRelease {
                project,
                pin,
                path,
                bead,
                urgency,
                reason,
                r#as,
            } => {
                assert_eq!(project, "flywheel");
                assert_eq!(pin, "AmberHarbor");
                assert_eq!(path, "src/pane.rs");
                assert_eq!(bead, "bd-1");
                assert_eq!(urgency.as_deref(), Some("high"));
                assert_eq!(reason.as_deref(), Some("blocked"));
                assert_eq!(r#as.as_deref(), Some("BlackGorge"));
            }
            other => panic!("expected RequestRelease, got {other:?}"),
        }

        let resp = Cli::try_parse_from([
            "flywheel",
            "release-response",
            "--project",
            "flywheel",
            "AmberHarbor",
            "--path",
            "src/pane.rs",
            "--status",
            "released",
            "--checkpoint",
            "abc",
            "--eta",
            "5",
            "--as",
            "BlackGorge",
        ])
        .expect("release-response parses");
        match resp.cmd {
            PeerCmd::ReleaseResponse {
                project,
                pin,
                path,
                status,
                checkpoint,
                eta,
                r#as,
            } => {
                assert_eq!(project, "flywheel");
                assert_eq!(pin, "AmberHarbor");
                assert_eq!(path, "src/pane.rs");
                assert_eq!(status, "released");
                assert_eq!(checkpoint.as_deref(), Some("abc"));
                assert_eq!(eta, Some(5));
                assert_eq!(r#as.as_deref(), Some("BlackGorge"));
            }
            other => panic!("expected ReleaseResponse, got {other:?}"),
        }

        let review = Cli::try_parse_from([
            "flywheel",
            "review-request",
            "--project",
            "flywheel",
            "AmberHarbor",
            "--bead",
            "bd-1",
            "--commit",
            "abc123",
            "--summary",
            "ready",
            "--as",
            "BlackGorge",
        ])
        .expect("review-request parses");
        match review.cmd {
            PeerCmd::ReviewRequest {
                project,
                pin,
                bead,
                commit,
                summary,
                r#as,
            } => {
                assert_eq!(project, "flywheel");
                assert_eq!(pin, "AmberHarbor");
                assert_eq!(bead, "bd-1");
                assert_eq!(commit, "abc123");
                assert_eq!(summary.as_deref(), Some("ready"));
                assert_eq!(r#as.as_deref(), Some("BlackGorge"));
            }
            other => panic!("expected ReviewRequest, got {other:?}"),
        }
    }

    #[test]
    fn directive_builds_the_p2p_mail() {
        let d = P2pDirective {
            verb: "request-release",
            project: "flywheel".to_string(),
            sender: "BlackGorge".to_string(),
            target_pin: Some("AmberHarbor".to_string()),
            path: "src/pane.rs".to_string(),
            body: json!({"verb":"request-release","path":"src/pane.rs"}),
        };
        let mail = d.mail_args("AmberHarbor");
        assert_eq!(mail[0], "mail");
        assert_eq!(mail[1], "send");
        assert!(mail.windows(2).any(|w| w == ["--project", "flywheel"]));
        assert!(mail.windows(2).any(|w| w == ["--as", "BlackGorge"]));
        assert!(mail.windows(2).any(|w| w == ["--to", "AmberHarbor"]));
        assert!(
            mail.windows(2)
                .any(|w| w == ["--subject", "p2p:request-release src/pane.rs"])
        );
        let confirm = d.confirmation(true);
        assert_eq!(confirm["verb"], "request-release");
        assert_eq!(confirm["sent"], true);
    }

    /// Intent reaches the crews touching an overlapping path, never just a
    /// local log line (bd-ncgyf).
    #[test]
    fn intent_targets_overlapping_reservation_holders() {
        let _g = crate::config::test_state_home();
        let project = format!("p2p-intent-{}", std::process::id());
        let mb = crate::mail::comms_mailbox().expect("mailbox");
        let rt = crate::mail::runtime().expect("runtime");
        let profile = toron_core::mailbox::AgentProfile {
            name: "CyanCove".into(),
            program: Some("opencode".into()),
            model: None,
            persona: None,
            task_description: None,
        };
        rt.block_on(mb.register_agent(&project, &profile))
            .expect("register the holder");
        rt.block_on(mb.file_reservation_paths(
            &project,
            "CyanCove",
            &["src/peer.rs".to_string()],
            Some(60),
            true,
            Some("test"),
        ))
        .expect("reserve");
        assert_eq!(
            overlapping_holders(&project, "src/peer.rs", "PurpleGorge"),
            vec!["CyanCove".to_string()],
            "the holder of the path is the intent recipient"
        );
        assert!(
            overlapping_holders(&project, "src/other.rs", "PurpleGorge").is_empty(),
            "a disjoint path reaches no holder"
        );
        assert!(
            overlapping_holders(&project, "src/peer.rs", "CyanCove").is_empty(),
            "a peer never receives its own intent"
        );
    }
}
