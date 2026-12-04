//! Command-group subcommand types, split from `main.rs` (bd-qbi8).
//! `Commands` (dispatch) stays in `main.rs`; one module per group lives here.

pub(crate) mod agent;
pub(crate) mod artifacts;
pub(crate) mod backend;
pub(crate) mod blocked_by;
pub(crate) mod build_break_statechart;
pub(crate) mod captain;
pub(crate) mod checkpoint;
#[cfg(test)]
pub(crate) mod clean_proof;
pub(crate) mod coalition;
pub(crate) mod commit;
#[cfg(test)]
#[path = "../commit_needles_tests.rs"]
pub(crate) mod commit_needles_tests;
pub(crate) mod config;
pub(crate) mod crew;
pub(crate) mod cron;
#[cfg(feature = "serve")]
pub(crate) mod daemon;
pub(crate) mod debate;
pub(crate) mod doorbell;
pub(crate) mod history;
pub(crate) mod integration;
pub(crate) mod integration_all;
pub(crate) mod internal;
pub(crate) mod judgment;
pub(crate) mod ledger;
pub(crate) mod loop_mode;
pub(crate) mod mail;
pub(crate) mod memory;
pub(crate) mod model;
pub(crate) mod peer;
pub(crate) mod policy;
pub(crate) mod prefer;
pub(crate) mod principles;
pub(crate) mod profile;
pub(crate) mod runs;
pub(crate) mod ship;
pub(crate) mod slot;
pub(crate) mod spawn;
pub(crate) mod squad;
pub(crate) mod stack;
pub(crate) mod stack_doctor;
pub(crate) mod stage;
pub(crate) mod standing_orders;
pub(crate) mod status;
pub(crate) mod swarm;
pub(crate) mod wave_gate;
pub(crate) mod work;
pub(crate) mod workflow;
pub(crate) mod worktree;
pub(crate) mod xproj;

pub(crate) use agent::{AgentCmd, cmd_agent};
pub(crate) use artifacts::ArtifactsCmd;
pub(crate) use backend::{BackendCmd, cmd_backend};
pub(crate) use captain::{CaptainCmd, cmd_captain};
pub(crate) use checkpoint::{CheckpointCmd, cmd_checkpoint};
pub(crate) use coalition::CoalitionCmd;
pub(crate) use commit::cmd_commit;
pub(crate) use config::{ConfigCmd, cmd_config};
pub(crate) use crew::{CrewCmd, cmd_crew};
pub(crate) use cron::CronCmd;
#[cfg(feature = "serve")]
pub(crate) use daemon::DaemonCmd;
pub(crate) use doorbell::{
    DoorbellCmd, cmd_doorbell_digest, cmd_doorbell_gc, cmd_doorbell_inject, cmd_doorbell_introduce,
    cmd_doorbell_re_inject, cmd_doorbell_roster, cmd_doorbell_start, cmd_doorbell_status,
    cmd_doorbell_stop, cmd_doorbell_subscribe, cmd_internal_doorbell,
};
pub(crate) use history::{
    cmd_analytics, cmd_audit, cmd_changes, cmd_history, cmd_resume, cmd_timeline,
};
pub(crate) use judgment::{JudgmentCmd, cmd_judgment};
pub(crate) use ledger::{LedgerCmd, cmd_ledger};
pub(crate) use loop_mode::LoopCmd;
pub(crate) use mail::{MailCmd, cmd_mail};
pub(crate) use memory::{MemoryCmd, cmd_memory};
pub(crate) use model::{ModelCmd, cmd_models};
pub(crate) use peer::{PeerCmd, cmd_peer};
pub(crate) use policy::{PolicyCmd, cmd_policy};
pub(crate) use prefer::cmd_prefer;
pub(crate) use principles::{PrinciplesCmd, cmd_principles};
pub(crate) use profile::ProfileCmd;
pub(crate) use runs::{RunsCmd, cmd_runs};
pub(crate) mod send;
pub(crate) use ship::{ShipCmd, cmd_ship};
pub(crate) use slot::{SlotCmd, cmd_slot};
pub(crate) use squad::SquadCmd;
pub(crate) use stack::{StackCmd, cmd_stack};
pub(crate) use stage::{StageCmd, cmd_stage};
pub(crate) use standing_orders::{StandingOrdersCmd, cmd_standing_orders};
pub(crate) use swarm::{SwarmCmd, cmd_retire, cmd_swarm};
pub(crate) use work::{WorkCmd, cmd_work};
pub(crate) use workflow::WorkflowCmd;
pub(crate) use worktree::{WorktreeCmd, cmd_worktree};
pub(crate) use xproj::{XprojCmd, cmd_xproj};
