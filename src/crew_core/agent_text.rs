// governed-by: bd-ofa1s
//! The ONE owner of agent-facing wake text (bd-ofa1s). Every line a human or
//! an agent reads in a pane is rendered here, in self-contained plain English:
//! it names who the wake is for, what happened, and the exact command to run.
//! No stack jargon leaks into these strings — `no_jargon_in_agent_text` below
//! is a build-time fence. Machine identity (event ids, watermarks) is typed
//! data, never parsed out of these strings (bd-tdpix).

use super::WakeKind;

/// The single neutral screen marker every agent-facing wake begins with.
/// `pane_screen::WAKE_PREFIXES` points here; there is no second constant.
pub const WAKE_PREFIX: &str = "[wake]";

/// Classify a rendered line by its plain-English lead, never by jargon tokens.
/// Kept beside the renderer so there is one source of truth for wake text.
pub(crate) fn classify(line: &str) -> WakeKind {
    let lower = line.to_ascii_lowercase();
    if lower.contains("system notice") {
        WakeKind::Notice
    } else if lower.contains("urgent mail") {
        WakeKind::ActNow
    } else if lower.contains("new mail") || lower.contains("new message") {
        WakeKind::AtIdle
    } else if lower.contains("a new job assignment") {
        WakeKind::Digest
    } else if lower.contains("a request to release")
        || lower.contains("file reservation conflict")
        || lower.contains("peer message from")
    {
        WakeKind::Peer
    } else {
        WakeKind::Digest
    }
}

/// One plain-English mail body asking a holder to free a path another agent
/// needs (bd-v7ucf). Names the requester, the paths and the exact read command;
/// never stack jargon. The same text is copied to the captain.
pub fn coordination_notice(
    holder: &str,
    requester: &str,
    paths: &[String],
    project: &str,
) -> String {
    let list = paths.join(", ");
    let scope = if project.is_empty() {
        String::new()
    } else {
        format!(" in project {project}")
    };
    let read = if project.is_empty() {
        "toron next".to_string()
    } else {
        format!("toron next --project {project} --as {holder}")
    };
    format!(
        "{holder}: {requester} could not commit {list}{scope} because you hold a file reservation on it. Please release it or reply to their message. Read it with the toron next tool (no MCP: {read})"
    )
}

/// One plain-English line naming the peer to contact about paths they hold
/// (bd-pezon). The captain is copied only on silence or a shared-build break.
pub fn peer_contact_notice(holder: &str, paths: &[String]) -> String {
    format!(
        "{holder} holds {}: mail {holder} first (flywheel collab), and copy the captain only if they stay silent or the shared build breaks",
        paths.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stack jargon a reader cannot act on; agent-facing text never carries it.
    const JARGON_TOKENS: &[&str] = &[
        "plane-P",
        "plane-S",
        "plane P",
        "plane S",
        "kind 9",
        "kind 14",
        "kind 42",
        "kind 43001",
        "kind 30031",
        "kind 20001",
        "(wm ",
        "rung",
        "corr=",
    ];

    /// bd-v7ucf: a holder mail is plain English and names the path and both pins.
    #[test]
    fn coordination_notice_is_plain_self_contained_english() {
        let notice = coordination_notice(
            "BoldCliff",
            "ScarletCove",
            &["src/a.rs".to_string()],
            "flywheel",
        );
        for token in JARGON_TOKENS {
            assert!(
                !notice.contains(token),
                "holder mail has {token:?}: {notice}"
            );
        }
        assert!(notice.contains("BoldCliff"), "{notice}");
        assert!(notice.contains("ScarletCove"), "{notice}");
        assert!(notice.contains("src/a.rs"), "{notice}");
        assert!(notice.contains("flywheel"), "{notice}");
        assert!(
            notice.to_ascii_lowercase().contains("read it with"),
            "{notice}"
        );
    }

    /// bd-pezon: a peer contact line is plain English and names both holder
    /// and paths.
    #[test]
    fn peer_contact_notice_is_plain_self_contained_english() {
        let line = peer_contact_notice("BoldCliff", &["src/a.rs".into(), "src/b.rs".into()]);
        for token in JARGON_TOKENS {
            assert!(!line.contains(token), "peer line has {token:?}: {line}");
        }
        assert!(
            line.contains("BoldCliff") && line.contains("src/a.rs") && line.contains("src/b.rs")
        );
        assert!(line.contains("mail BoldCliff first"), "{line}");
        assert!(
            line.contains("copy the captain only if they stay silent"),
            "{line}"
        );
    }

    #[test]
    fn no_jargon_in_agent_text() {
        let src = include_str!("agent_text.rs");
        let shipped = src.split("#[cfg(test)]").next().expect("test marker");
        for token in JARGON_TOKENS {
            assert!(
                !shipped.contains(token),
                "agent-facing text must not contain {token:?}",
            );
        }
    }

    #[test]
    fn classify_uses_plain_english_not_jargon() {
        assert_eq!(classify("[wake] You have urgent mail"), WakeKind::ActNow);
        assert_eq!(classify("[wake] You have new mail"), WakeKind::AtIdle);
        assert_eq!(
            classify("[wake] Peer message from BoldCliff"),
            WakeKind::Peer
        );
        assert_eq!(classify("[wake] A system notice"), WakeKind::Notice);
        assert_eq!(classify("anything else"), WakeKind::Digest);
    }
}
