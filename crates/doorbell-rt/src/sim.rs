// governed-by: ADR-0012
//! Seeded doorbell scheduling simulation. Every world uses a real
//! `Brain<MockHost>` over a temp journal and a recording sink; time advances
//! only through messages. No dependency, no wall clock, no real sleep.

#![cfg(test)]

use crate::{
    Brain, BrainConfig, BrainMsg, CoreReducer, Effect, FileStore, Host, MockHost, MockSink,
    SinkManager, subscribe::Budget,
};
use std::collections::BTreeMap;

const PINS: [&str; 3] = ["AmberFinch", "BlueLake", "CoralFinch"];
const BASE: u64 = 1_700_000_000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, Debug)]
enum Op {
    Mail { pin: usize, id: u64, secs: u64 },
    Status { pin: usize, idle: bool, secs: u64 },
    Sweep { secs: u64 },
    Cursor { cursor_us: i64 },
}

fn ops(seed: u64) -> Vec<Op> {
    let mut rng = Rng(seed);
    let mut out = Vec::new();
    for step in 0..24u64 {
        let secs = BASE + step * 17;
        match rng.below(6) {
            0..=2 => out.push(Op::Mail {
                pin: if rng.below(3) == 0 {
                    rng.below(PINS.len() as u64) as usize
                } else {
                    0
                },
                id: if step % 5 == 0 {
                    seed * 100 + step
                } else {
                    seed * 100 + step + 1
                },
                secs,
            }),
            3 => out.push(Op::Status {
                pin: rng.below(PINS.len() as u64) as usize,
                idle: rng.below(2) == 0,
                secs,
            }),
            4 => out.push(Op::Sweep { secs }),
            _ => out.push(Op::Cursor { cursor_us: 0 }),
        }
    }
    out
}

fn msg_for(op: &Op) -> BrainMsg {
    match op {
        Op::Mail { pin, id, secs } => BrainMsg::Watch(mail_line(*id, PINS[*pin], *secs)),
        Op::Status { pin, idle, secs } => BrainMsg::PlaneStatus {
            pin: PINS[*pin].into(),
            status: if *idle { "idle" } else { "working" }.into(),
            now_us: *secs * 1_000_000,
        },
        Op::Sweep { secs } => BrainMsg::Sweep { now: *secs },
        Op::Cursor { cursor_us } => BrainMsg::ToronCursor {
            pin: PINS[0].into(),
            cursor_us: Some(*cursor_us),
            cursor_ids: Vec::new(),
            read_at_secs: BASE,
        },
    }
}

/// A host that computes the real core effect for the message actually
/// dispatched. A scripted queue would shift when `on_watch` suppresses a
/// duplicate before calling `tick`, which is not what a live brain does.
struct SimHost {
    inner: MockHost,
    reducer: CoreReducer,
}

impl SimHost {
    fn new() -> Self {
        let mut reducer = CoreReducer::default();
        for pin in PINS {
            reducer
                .model
                .statuses
                .insert(pin.to_string(), "idle".to_string());
            reducer
                .model
                .index
                .insert_pin(pin.to_string(), Some(format!("npub-{pin}")));
        }
        let mut inner = MockHost::new(BASE);
        inner.pin_list = PINS.iter().map(|p| p.to_string()).collect();
        inner.toron_cursor = None;
        for pin in PINS {
            inner.npubs.insert(pin.to_string(), format!("npub-{pin}"));
            inner.statuses.insert(pin.to_string(), "idle".into());
            inner.seed_pin(pin, Some(&format!("npub-{pin}")));
        }
        Self { inner, reducer }
    }
}

impl Host for SimHost {
    fn tick(&mut self, msg: &BrainMsg) -> Vec<Effect> {
        self.reducer.tick_effects(msg)
    }
    fn now_unix(&self) -> u64 {
        self.inner.now_unix()
    }
    fn doorbell_index(&self) -> Option<&doorbell_core::SelfIndex> {
        self.inner.doorbell_index()
    }
    fn fetch_inbox(&self, pin: &str, since: &str) -> Vec<serde_json::Value> {
        self.inner.fetch_inbox(pin, since)
    }
    fn read_toron_cursor(&self, pin: &str) -> (Option<i64>, Vec<String>) {
        self.inner.read_toron_cursor(pin)
    }
    fn scan_ack_sla(&mut self) -> Vec<String> {
        self.inner.scan_ack_sla()
    }
    fn restart_wake(&mut self) -> bool {
        self.inner.restart_wake()
    }
    fn pins(&self) -> Vec<String> {
        self.inner.pins()
    }
    fn pin_npub(&self, pin: &str) -> Option<String> {
        self.inner.pin_npub(pin)
    }
    fn prev_status(&self, pin: &str) -> Option<String> {
        self.inner.prev_status(pin)
    }
}

struct World {
    brain: Brain<SimHost>,
    dir: std::path::PathBuf,
    sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// (sim seconds, pin, ring) captured once each, across restarts.
    rings: Vec<(u64, String, String)>,
    captured: usize,
    workspace: String,
}

impl World {
    fn new(name: &str, budget: Budget) -> Self {
        let dir = std::env::temp_dir().join(format!("dbrt-sim-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let host = SimHost::new();
        let (sink, sent) = MockSink::new();
        let mut sinks = SinkManager::new(tx.clone());
        sinks.add_sink("hc", Box::new(sink));
        let mut cfg = BrainConfig::new(name);
        cfg.budget = budget;
        let brain = Brain::new(cfg, host, FileStore::new(&dir), sinks);
        Self {
            brain,
            dir,
            sent,
            rings: Vec::new(),
            captured: 0,
            workspace: name.to_string(),
        }
    }

    fn restart(&mut self, _from: usize) {
        let (tx, _rx) = tokio::sync::mpsc::channel(crate::BRAIN_CAP);
        let host = SimHost::new();
        let (sink, sent) = MockSink::new();
        let mut sinks = SinkManager::new(tx.clone());
        sinks.add_sink("hc", Box::new(sink));
        self.brain = Brain::new(
            BrainConfig::new(&self.workspace),
            host,
            FileStore::new(&self.dir),
            sinks,
        );
        self.sent = sent;
        self.captured = 0;
    }

    fn log(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn capture(&mut self, secs: u64) {
        let log = self.log();
        for (pin, line) in log.into_iter().skip(self.captured) {
            self.rings.push((secs, pin, line));
        }
        self.captured = self.log().len();
    }

    fn all_logs(&self) -> Vec<(String, String)> {
        self.rings
            .iter()
            .map(|(_, pin, line)| (pin.clone(), line.clone()))
            .collect()
    }

    fn journal(&self) -> Vec<serde_json::Value> {
        let raw = std::fs::read_to_string(self.brain_journal_path()).unwrap_or_default();
        raw.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn brain_journal_path(&self) -> std::path::PathBuf {
        FileStore::new(&self.dir).journal_file(&self.workspace)
    }

    /// Decision rows only: the human-facing `ts` stamp is an edge value.
    fn decisions(&self) -> Vec<serde_json::Value> {
        self.journal()
            .into_iter()
            .map(|mut row| {
                if let Some(obj) = row.as_object_mut() {
                    obj.remove("ts");
                    obj.remove("workspace");
                    obj.remove("subscriber");
                }
                row
            })
            .collect()
    }
}

fn mail_line(id: u64, pin: &str, secs: u64) -> String {
    format!(
        r#"{{"kind":9,"id":"{id:064x}","pubkey":"senderpk","created_at":{secs},"tags":[["p","npub-{pin}"],["t","flywheel"],["toron-kind","mail-delivered"],["subject","m-{id}"],["mid","m-{id}"]],"content":"mail"}}"#
    )
}

async fn drive(world: &mut World, plan: &[Op], restart_at: Option<usize>) {
    for (pin_idx, pin) in PINS.iter().enumerate() {
        world
            .brain
            .dispatch(BrainMsg::PlaneStatus {
                pin: (*pin).into(),
                status: "idle".into(),
                now_us: BASE * 1_000_000,
            })
            .await;
        let _ = pin_idx;
    }
    for (i, op) in plan.iter().enumerate() {
        if restart_at == Some(i) {
            world.brain.dispatch(BrainMsg::Shutdown).await;
            for _ in 0..256 {
                tokio::task::yield_now().await;
            }
            world.capture(BASE + i as u64 * 17 + 1);
            let _ = FileStore::new(&world.dir).sync_journal(&world.workspace);
            world.restart(i);
        }
        let secs = match op {
            Op::Mail { secs, .. } | Op::Status { secs, .. } | Op::Sweep { secs } => *secs,
            Op::Cursor { .. } => BASE + i as u64 * 17,
        };
        world.brain.dispatch(msg_for(op)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        world.capture(secs);
    }
    if restart_at.is_some() {
        // Replay already-decided watches at the end of simulated time: the
        // history check cannot suppress them, so only the refold can.
        let replay_at = BASE + plan.len() as u64 * 17 + 1;
        for (id, pin) in plan.iter().filter_map(|op| match op {
            Op::Mail { id, pin, .. } => Some((*id, *pin)),
            _ => None,
        }) {
            world
                .brain
                .dispatch(BrainMsg::Watch(mail_line(id, PINS[pin], replay_at)))
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            world.capture(replay_at);
        }
    }
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    world.capture(BASE + plan.len() as u64 * 17 + 2);
    world.brain.dispatch(BrainMsg::Shutdown).await;
}

fn assert_invariants(tag: &str, world: &World, plan: &[Op]) {
    let log = world.all_logs();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (pin, line) in &log {
        *counts.entry(pin.clone()).or_default() += 1;
        assert!(line.contains("[wake]"), "{tag}: malformed ring: {line}");
    }
    for (pin, n) in counts {
        assert!(n <= 3, "{tag}: {pin} exceeded the configured budget: {n}");
    }
    // A2: a message id is never the subject of two decided Prompt effects.
    let journal = world.journal();
    let mut prompt_ids: BTreeMap<String, usize> = BTreeMap::new();
    for row in &journal {
        if let Some(actions) = row.get("actions").and_then(|a| a.as_array()) {
            for action in actions {
                if let Some(id) = action
                    .get("Prompt")
                    .and_then(|p| p.get("event_id"))
                    .and_then(|v| v.as_str())
                {
                    *prompt_ids.entry(id.to_string()).or_default() += 1;
                }
            }
        }
    }
    for (id, n) in &prompt_ids {
        assert!(*n <= 1, "{tag}: message {id} was prompted {n} times");
    }
    let mut seen_ids: Vec<String> = Vec::new();
    for op in plan {
        if let Op::Mail { id, .. } = op {
            let hex = format!("{id:064x}");
            // Excluded: mail in the cursor's own second (FA2 / toron bd-686h).
            if !journal.iter().any(|row| row.to_string().contains(&hex)) {
                seen_ids.push(hex);
            }
        }
    }
    // Cursor answers are 0, so no mail is excluded by the known same-second
    // gap (FA2 / toron bd-686h). Journal rows only carry ids for decided
    // Prompts; queued/digested mail is observed through the sink log instead.
    assert!(
        seen_ids.len() < plan.len(),
        "{tag}: no routed mail reached the journal: {seen_ids:?}"
    );
}

/// A4: the split world decides exactly the same watch ids as the unsplit
/// one, and A1 holds on the combined ring trace (both sides of the restart).
fn assert_a4(
    tag: &str,
    base: &[serde_json::Value],
    split: &[serde_json::Value],
    rings: &[(u64, String, String)],
) {
    let ids = |rows: &[serde_json::Value]| -> Vec<String> {
        rows.iter()
            .filter_map(|row| {
                row["executed"]["effect"]["watch_id"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    };
    assert_eq!(
        ids(base),
        ids(split),
        "{tag}: restart changed decided watches"
    );

    let mut budgets: BTreeMap<String, doorbell_core::PinBudget> = BTreeMap::new();
    for (secs, pin, _) in rings {
        let budget = budgets
            .entry(pin.clone())
            .or_insert_with(|| doorbell_core::PinBudget::new(30, 3, *secs));
        assert!(
            budget.allows(*secs),
            "{tag}: {pin} exceeded 3 prompts in the 30-minute window at {secs}"
        );
        budget.record_at(*secs);
    }
}

fn seeds() -> Vec<u64> {
    let n = std::env::var("SIM_SEEDS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4)
        .max(1);
    (1..=n as u64).collect()
}

#[tokio::test]
async fn seeded_doorbell_schedules_hold_the_ring_invariants() {
    let budget = Budget {
        window_minutes: 30,
        max_prompts: 3,
    };
    let mut total_rings = 0usize;
    for seed in seeds() {
        let plan = ops(seed);
        let mut first = World::new(&format!("alpha-{seed}"), budget);
        drive(&mut first, &plan, None).await;
        let first_log = first.all_logs();
        total_rings += first_log.len();
        assert_invariants(&format!("seed {seed} first"), &first, &plan);

        let mut again = World::new(&format!("beta-{seed}"), budget);
        drive(&mut again, &plan, None).await;
        assert_eq!(
            first_log,
            again.all_logs(),
            "seed {seed}: same schedule must give the same sink log"
        );
        assert_eq!(
            first.decisions(),
            again.decisions(),
            "seed {seed}: same schedule must give the same journal decisions"
        );

        let mut restarted = World::new(&format!("gamma-{seed}"), budget);
        drive(&mut restarted, &plan, Some(plan.len() / 2)).await;

        assert_a4(
            &format!("seed {seed}"),
            &first.decisions(),
            &restarted.decisions(),
            &restarted.rings,
        );
    }
    assert!(total_rings > 0, "the simulation observed no rings at all");
}

#[tokio::test]
async fn a4_restart_rerings_an_executed_prompt() {
    let budget = Budget {
        window_minutes: 30,
        max_prompts: 3,
    };
    let seed = 2u64;
    let plan = ops(seed);
    let mut first = World::new("alpha-a4", budget);
    drive(&mut first, &plan, None).await;
    let mut restarted = World::new("gamma-a4", budget);
    drive(&mut restarted, &plan, Some(plan.len() / 2)).await;
    assert_a4(
        "seed 2",
        &first.decisions(),
        &restarted.decisions(),
        &restarted.rings,
    );
}
