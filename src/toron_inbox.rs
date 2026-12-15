//! toron's comms inbox as flywheel reaches it (architecture step 4).
//!
//! toron serve is the only writer of toron's store, so flywheel's own system
//! facts (`lead@1`, `context@1`, `role@1`, steers and notifies) go through
//! [`RemoteInbox`]. When toron serve is down every call fails: flywheel stops
//! instead of writing a second copy of the truth.
//!
//! [`InboxPort`] is the handful of store calls flywheel makes. The serve picks
//! every message id at append (`mint`), so [`InboxPort::claim_epoch`] and
//! [`InboxPort::ingest_seq_for`] on the remote side are placeholders the serve
//! replaces. An envelope whose `from` is the operator this port was given is
//! signed by the serve's own operator key. Unit tests drive the same logic
//! against an in-memory [`InboxStore`].

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use toron_core::delivery::Reject;
use toron_core::envelope::Envelope;
use toron_core::inbox::{
    Appended, ContextFact, EpochClaim, HeadRow, InboxError, InboxStore, LeadRow, RoleFact,
};

/// The store calls flywheel makes against toron's comms inbox.
#[allow(async_fn_in_trait)]
pub trait InboxPort {
    async fn roles(&self, context: &str) -> Result<Vec<RoleFact>, InboxError>;
    async fn role_of(&self, context: &str, npub: &str) -> Result<Option<RoleFact>, InboxError>;
    async fn context_of(&self, context: &str) -> Result<Option<ContextFact>, InboxError>;
    async fn lead_of(&self, context: &str) -> Result<Option<LeadRow>, InboxError>;
    /// Newest offset of `npub`'s mail.
    async fn head(&self, npub: &str) -> Result<u64, InboxError>;
    /// `npub`'s own cursor (the one `toron next` commits).
    async fn cursor(&self, npub: &str) -> Result<u64, InboxError>;
    async fn unread_head(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError>;
    async fn pending_urgent(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError>;
    async fn claim_epoch(&self, producer: &str, holder: &str) -> Result<EpochClaim, InboxError>;
    async fn ingest_seq_for(&self, producer: &str, to: &str) -> Result<(u64, u64), InboxError>;
    async fn append_envelope(&self, env: &Envelope) -> Result<Appended, InboxError>;
}

impl InboxPort for InboxStore {
    async fn roles(&self, context: &str) -> Result<Vec<RoleFact>, InboxError> {
        Ok(InboxStore::roles(self, context).await?)
    }
    async fn role_of(&self, context: &str, npub: &str) -> Result<Option<RoleFact>, InboxError> {
        Ok(InboxStore::role_of(self, context, npub).await?)
    }
    async fn context_of(&self, context: &str) -> Result<Option<ContextFact>, InboxError> {
        Ok(InboxStore::context_of(self, context).await?)
    }
    async fn lead_of(&self, context: &str) -> Result<Option<LeadRow>, InboxError> {
        Ok(InboxStore::lead_of(self, context).await?)
    }
    async fn head(&self, npub: &str) -> Result<u64, InboxError> {
        Ok(InboxStore::head(self, npub).await?)
    }
    async fn cursor(&self, npub: &str) -> Result<u64, InboxError> {
        Ok(InboxStore::cursor(self, npub, npub).await?)
    }
    async fn unread_head(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError> {
        InboxStore::unread_head(self, npub, after).await
    }
    async fn pending_urgent(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError> {
        InboxStore::pending_urgent(self, npub, after).await
    }
    async fn claim_epoch(&self, producer: &str, holder: &str) -> Result<EpochClaim, InboxError> {
        Ok(InboxStore::claim_epoch(self, producer, holder).await?)
    }
    async fn ingest_seq_for(&self, producer: &str, to: &str) -> Result<(u64, u64), InboxError> {
        InboxStore::ingest_seq_for(self, producer, to).await
    }
    async fn append_envelope(&self, env: &Envelope) -> Result<Appended, InboxError> {
        InboxStore::append_envelope(self, env).await
    }
}

/// toron's comms inbox through toron serve's `/v1/comms`.
#[derive(Clone, Debug)]
pub struct RemoteInbox {
    /// toron serve's address, resolved once.
    base: String,
    /// Whose facts these are; a captain's seat must name its own project.
    project: String,
    /// The placeholder producer the serve signs for with its operator key:
    /// the project's system producer.
    operator: String,
}

impl RemoteInbox {
    /// The inbox as `project`'s system producer sees it.
    pub fn for_project(project: &str) -> Self {
        Self {
            base: crate::toron_http::base_url(),
            project: project.to_string(),
            operator: crate::inbox_ports::system_producer(project),
        }
    }

    fn call(&self, body: &Value) -> Result<Value, InboxError> {
        let down = |e: String| InboxError::Store(sqlx::Error::Protocol(e));
        let (status, v) = crate::toron_http::post_v1_at(&self.base, "/v1/comms", body)
            .map_err(|e| down(format!("{e:#}")))?;
        match status {
            200 => Ok(v),
            422 => Err(
                match serde_json::from_value::<Reject>(v["refused"].clone()) {
                    Ok(r) => InboxError::Reject(r),
                    Err(_) => down(v["error"].as_str().unwrap_or("refused").to_string()),
                },
            ),
            _ => Err(down(format!(
                "toron serve answered {status}: {}",
                v["error"].as_str().unwrap_or_default()
            ))),
        }
    }

    fn read<T: DeserializeOwned>(&self, body: Value) -> Result<T, InboxError> {
        let v = self.call(&body)?;
        serde_json::from_value(v).map_err(|e| {
            InboxError::Store(sqlx::Error::Protocol(format!(
                "toron serve sent an unreadable answer: {e}"
            )))
        })
    }

    fn levels(&self, npub: &str, after: Option<u64>) -> Result<Value, InboxError> {
        self.call(&json!({"verb": "levels", "npub": npub, "after": after}))
    }
}

impl InboxPort for RemoteInbox {
    async fn roles(&self, context: &str) -> Result<Vec<RoleFact>, InboxError> {
        self.read(json!({"verb": "roles", "context": context}))
    }
    async fn role_of(&self, context: &str, npub: &str) -> Result<Option<RoleFact>, InboxError> {
        self.read(json!({"verb": "role_of", "context": context, "npub": npub}))
    }
    async fn context_of(&self, context: &str) -> Result<Option<ContextFact>, InboxError> {
        self.read(json!({"verb": "context_of", "context": context}))
    }
    async fn lead_of(&self, context: &str) -> Result<Option<LeadRow>, InboxError> {
        self.read(json!({"verb": "lead_of", "context": context}))
    }
    async fn head(&self, npub: &str) -> Result<u64, InboxError> {
        Ok(self.levels(npub, None)?["head"].as_u64().unwrap_or(0))
    }
    async fn cursor(&self, npub: &str) -> Result<u64, InboxError> {
        Ok(self.levels(npub, None)?["cursor"].as_u64().unwrap_or(0))
    }
    async fn unread_head(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError> {
        let v = self.levels(npub, Some(after))?;
        Ok(serde_json::from_value(v["unread_head"].clone()).unwrap_or(None))
    }
    async fn pending_urgent(&self, npub: &str, after: u64) -> Result<Option<HeadRow>, InboxError> {
        let v = self.levels(npub, Some(after))?;
        Ok(serde_json::from_value(v["pending_urgent"].clone()).unwrap_or(None))
    }
    /// The serve claims the epoch when it appends; this is its placeholder.
    async fn claim_epoch(&self, producer: &str, _holder: &str) -> Result<EpochClaim, InboxError> {
        Ok(EpochClaim {
            producer: producer.to_string(),
            epoch: 0,
            previous: None,
        })
    }
    /// The serve picks the id when it appends; this is its placeholder.
    async fn ingest_seq_for(&self, _producer: &str, _to: &str) -> Result<(u64, u64), InboxError> {
        Ok((0, 0))
    }
    async fn append_envelope(&self, env: &Envelope) -> Result<Appended, InboxError> {
        env.validate()?;
        let as_operator = self.operator == env.from;
        let raw = serde_json::to_string(env)
            .map_err(|e| InboxError::Store(sqlx::Error::Protocol(format!("envelope: {e}"))))?;
        let v = self.call(&json!({
            "verb": "append", "envelope": raw, "project": self.project,
            "mint": true, "as_operator": as_operator,
        }))?;
        Ok(Appended {
            offset: v["offset"].as_u64().unwrap_or(0),
            replay: v["replay"].as_bool().unwrap_or(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lead_claim::{LeadStep, sync_lead_in};
    use crate::spawn_facts::append_spawn_facts;
    use toron_core::authority::Role;
    use toron_core::topology::Topology;

    /// Through a real toron serve: the serve mints the ids and signs the
    /// system facts, the facts read back, and a repeat writes nothing.
    #[test]
    fn system_facts_go_through_the_serve() {
        let project = "remote-inbox-facts";
        let inbox = RemoteInbox::for_project(project);
        let captain = "c1".repeat(32);
        let wrote = crate::mail::block_on(append_spawn_facts(
            &inbox,
            project,
            Topology::Swarm,
            &captain,
            Role::Captain,
        ))
        .expect("facts append");
        assert_eq!(wrote, Some("context@1 and role@1"));
        let again = crate::mail::block_on(append_spawn_facts(
            &inbox,
            project,
            Topology::Swarm,
            &captain,
            Role::Captain,
        ))
        .expect("facts read");
        assert_eq!(again, None, "the facts are current");
        let role = crate::mail::block_on(inbox.role_of(project, &captain))
            .expect("role read")
            .expect("role fact");
        assert_eq!(role.role, Role::Captain);

        let holder = crate::lead_claim::lead_holder(project);
        let step = crate::mail::block_on(sync_lead_in(&inbox, project, project, &holder, 0))
            .expect("lead claim");
        assert!(matches!(step, LeadStep::Appended(_)), "{step:?}");
        let row = crate::mail::block_on(inbox.lead_of(project))
            .expect("lead read")
            .expect("lead row");
        assert_eq!(row.holder, holder);
    }

    /// Decision 3: with toron serve down flywheel stops. Nothing falls back
    /// to opening toron's store, so the lead claim fails instead of forking
    /// the truth.
    #[test]
    fn with_the_serve_down_a_system_fact_is_refused() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
        let base = format!("http://{}", closed.local_addr().expect("addr"));
        drop(closed);
        let project = "remote-inbox-down";
        let inbox = RemoteInbox {
            base,
            ..RemoteInbox::for_project(project)
        };
        let holder = crate::lead_claim::lead_holder(project);
        let step = crate::mail::block_on(sync_lead_in(&inbox, project, project, &holder, 0));
        let err = format!("{:?}", step.expect_err("no serve, no lead"));
        assert!(err.contains("did not answer"), "{err}");
    }
}
