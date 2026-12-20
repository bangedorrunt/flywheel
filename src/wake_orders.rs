//! Carry out toron's wake orders (toron ADR-0049).
//!
//! toron serve alone decides when a seat must be woken by a typed note
//! instead of its in-seat adapter. This loop, in the flywheel daemon, only
//! carries an order out: ask toron whether it still stands, check that the
//! pane toron names is this seat's own, refuse a pane whose input line holds
//! someone's typing, type the
//! note into a pane that reports idle or done, and say what happened. A
//! refusal is a deferral; toron offers the order again later. flywheel keeps
//! no wake policy of its own.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::json;

/// How long one `orders` call waits for an order before asking again.
const WAIT_MS: u64 = 25_000;

/// One order, as toron sends it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub project: String,
    pub pin: String,
    pub count: u64,
    pub note: String,
    /// The pane toron has bound to the seat: the only pane the note may go to.
    pub pane: String,
}

/// What became of one order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// toron withdrew it (the work was picked up, or an adapter is back).
    Withdrawn,
    /// The note was typed.
    Delivered,
    /// Nothing was typed; toron offers it again later.
    Deferred(String),
}

/// toron's side of the conversation.
pub trait Orders {
    fn wait(&self, wait_ms: u64) -> Result<Vec<Order>>;
    fn check(&self, id: u64) -> Result<Option<Order>>;
    fn report(&self, id: u64, delivered: bool) -> Result<()>;
}

/// Who lives in a pane: the harness of the live seat with this pin in this
/// pane, or `None` when the pane is not that seat's (retired, rebound, or
/// another project's seat with the same pin).
pub trait Seats {
    fn harness(&self, pin: &str, pane: &str) -> Option<String>;
}

/// The pane: read its input line, type the note behind the idle gate.
pub trait Pane {
    fn may_type(&self, project: &str, harness: &str, pane: &str) -> Result<(), String>;
    fn type_note(&self, pane: &str, note: &str) -> Result<(), String>;
}

/// Carry out one order.
pub fn carry_out(
    order: &Order,
    orders: &dyn Orders,
    seats: &dyn Seats,
    pane: &dyn Pane,
) -> Outcome {
    let order = match orders.check(order.id) {
        Ok(Some(order)) => order,
        Ok(None) => return Outcome::Withdrawn,
        Err(e) => return Outcome::Deferred(format!("toron did not confirm the order: {e:#}")),
    };
    let Some(harness) = seats.harness(&order.pin, &order.pane) else {
        return Outcome::Deferred(format!(
            "pane {} is not {}'s live seat",
            order.pane, order.pin
        ));
    };
    if let Err(why) = pane.may_type(&order.project, &harness, &order.pane) {
        return Outcome::Deferred(why);
    }
    match pane.type_note(&order.pane, &order.note) {
        Ok(()) => Outcome::Delivered,
        Err(why) => Outcome::Deferred(why),
    }
}

/// Carry out one order and tell toron what happened.
pub fn handle(order: &Order, orders: &dyn Orders, seats: &dyn Seats, pane: &dyn Pane) -> Outcome {
    let outcome = carry_out(order, orders, seats, pane);
    let delivered = match &outcome {
        Outcome::Withdrawn => return outcome,
        Outcome::Delivered => {
            crate::wake_measure::ring(
                crate::wake_measure::FALLBACK,
                &order.project,
                &order.pin,
                &order.id.to_string(),
                None,
                None,
            );
            true
        }
        Outcome::Deferred(why) => {
            eprintln!("flywheel: wake note for {} deferred: {why}", order.pin);
            false
        }
    };
    if let Err(e) = orders.report(order.id, delivered) {
        eprintln!("flywheel: wake order {} not reported: {e:#}", order.id);
    }
    outcome
}

/// toron serve over `/v1/wake` (operator only: this daemon).
pub struct Toron;

impl Toron {
    fn call(verb: serde_json::Value) -> Result<serde_json::Value> {
        let (status, v) = crate::toron_http::post_v1("/v1/wake", &verb)?;
        if status != 200 {
            return Err(anyhow!(
                "toron serve answered {status} to {}: {v}",
                verb["verb"]
            ));
        }
        Ok(v)
    }
}

impl Orders for Toron {
    fn wait(&self, wait_ms: u64) -> Result<Vec<Order>> {
        let v = Self::call(json!({"verb": "orders", "wait_ms": wait_ms}))?;
        Ok(serde_json::from_value(v["orders"].clone())?)
    }

    fn check(&self, id: u64) -> Result<Option<Order>> {
        let v = Self::call(json!({"verb": "check", "id": id}))?;
        Ok(serde_json::from_value(v["order"].clone())?)
    }

    fn report(&self, id: u64, delivered: bool) -> Result<()> {
        let outcome = if delivered { "delivered" } else { "deferred" };
        Self::call(json!({"verb": "report", "id": id, "outcome": outcome})).map(drop)
    }
}

/// flywheel's seat records.
pub struct SeatRecords(pub PathBuf);

impl Seats for SeatRecords {
    fn harness(&self, pin: &str, pane: &str) -> Option<String> {
        let mut seats = crate::seat_record::list(&self.0, None)
            .ok()?
            .into_iter()
            .filter(|s| s.pin == pin && s.retired_ms.is_none() && s.pane.as_deref() == Some(pane));
        let seat = seats.next()?;
        // Two live seats claiming one pane: the records are wrong, type nothing.
        if seats.next().is_some() {
            return None;
        }
        Some(seat.harness.unwrap_or_default())
    }
}

/// The live pane plane.
pub struct Plane(pub Box<dyn crate::backend::MultiplexerBackend>);

impl Pane for Plane {
    fn may_type(&self, project: &str, harness: &str, pane: &str) -> Result<(), String> {
        let reader = crate::pane_read::PlaneReader(self.0.as_ref());
        let input = crate::pane_read::gate(&reader, harness, pane, project, None)?;
        if crate::pane_screen::may_inject(input) {
            Ok(())
        } else if crate::pane_screen::wake_queued(input) {
            Err("a wake note is already waiting in the input line".into())
        } else {
            Err("someone is typing in the input line".into())
        }
    }

    fn type_note(&self, pane: &str, note: &str) -> Result<(), String> {
        self.0
            .wake_prompt(pane, note)
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// Run for the life of the daemon: take orders, carry them out, report.
pub fn spawn(cfg: crate::config::Config) {
    std::thread::spawn(move || {
        let seats = SeatRecords(crate::config::state_dir());
        loop {
            let orders = match Toron.wait(WAIT_MS) {
                Ok(orders) => orders,
                Err(_) => {
                    // toron serve is down or restarting: its orders wait.
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            if orders.is_empty() {
                continue;
            }
            let plane = match crate::backend::factory::multiplexer_backend(&cfg) {
                Ok(backend) => Plane(backend),
                Err(e) => {
                    eprintln!("flywheel: wake orders: no pane plane: {e}");
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            for order in &orders {
                handle(order, &Toron, &seats, &plane);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeToron {
        standing: bool,
        reports: RefCell<Vec<(u64, bool)>>,
    }

    impl Orders for FakeToron {
        fn wait(&self, _: u64) -> Result<Vec<Order>> {
            Ok(vec![order()])
        }
        fn check(&self, _: u64) -> Result<Option<Order>> {
            Ok(self.standing.then(order))
        }
        fn report(&self, id: u64, delivered: bool) -> Result<()> {
            self.reports.borrow_mut().push((id, delivered));
            Ok(())
        }
    }

    /// The one live seat: (pin, pane, harness).
    struct OneSeat(Option<(String, String, String)>);

    impl Seats for OneSeat {
        fn harness(&self, pin: &str, pane: &str) -> Option<String> {
            self.0
                .as_ref()
                .filter(|(p, n, _)| p == pin && n == pane)
                .map(|(_, _, h)| h.clone())
        }
    }

    struct FakePane {
        typing: bool,
        busy: bool,
        typed: RefCell<Vec<(String, String)>>,
    }

    impl Pane for FakePane {
        fn may_type(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            if self.typing {
                Err("someone is typing in the input line".into())
            } else {
                Ok(())
            }
        }
        fn type_note(&self, pane: &str, note: &str) -> Result<(), String> {
            if self.busy {
                return Err("wake refused: pane is not at a prompt".into());
            }
            self.typed.borrow_mut().push((pane.into(), note.into()));
            Ok(())
        }
    }

    fn order() -> Order {
        Order {
            id: 7,
            project: "chie".into(),
            pin: "Bea".into(),
            count: 2,
            note: toron_core::fallback::note(2),
            pane: "pane-1".into(),
        }
    }

    fn toron(standing: bool) -> FakeToron {
        FakeToron {
            standing,
            reports: RefCell::new(Vec::new()),
        }
    }

    fn pane(typing: bool, busy: bool) -> FakePane {
        FakePane {
            typing,
            busy,
            typed: RefCell::new(Vec::new()),
        }
    }

    fn seat() -> OneSeat {
        OneSeat(Some(("Bea".into(), "pane-1".into(), "claude".into())))
    }

    #[test]
    fn a_standing_order_types_the_note_once_and_reports_it() {
        let (t, p) = (toron(true), pane(false, false));
        assert_eq!(handle(&order(), &t, &seat(), &p), Outcome::Delivered);
        assert_eq!(
            p.typed.borrow().as_slice(),
            &[(
                "pane-1".to_string(),
                "[wake from toron] when you are free, call the toron next tool or run toron next (2 new)".to_string()
            )]
        );
        assert_eq!(t.reports.borrow().as_slice(), &[(7, true)]);
    }

    #[test]
    fn a_withdrawn_order_types_nothing_and_reports_nothing() {
        let (t, p) = (toron(false), pane(false, false));
        assert_eq!(handle(&order(), &t, &seat(), &p), Outcome::Withdrawn);
        assert!(p.typed.borrow().is_empty());
        assert!(t.reports.borrow().is_empty());
    }

    #[test]
    fn a_typed_line_a_busy_pane_or_no_pane_defers() {
        for (seats, p) in [
            (seat(), pane(true, false)),
            (seat(), pane(false, true)),
            (OneSeat(None), pane(false, false)),
            // The same pin in another pane (another project's seat, or a
            // rebind): never typed into.
            (
                OneSeat(Some(("Bea".into(), "pane-9".into(), "claude".into()))),
                pane(false, false),
            ),
            // Another seat now lives in the bound pane.
            (
                OneSeat(Some(("Cyd".into(), "pane-1".into(), "claude".into()))),
                pane(false, false),
            ),
        ] {
            let t = toron(true);
            assert!(matches!(
                handle(&order(), &t, &seats, &p),
                Outcome::Deferred(_)
            ));
            assert!(p.typed.borrow().is_empty());
            assert_eq!(t.reports.borrow().as_slice(), &[(7, false)]);
        }
    }

    #[test]
    fn a_queued_note_reads_as_ours_not_the_operators() {
        let note = toron_core::fallback::note(1);
        assert!(
            crate::pane_screen::WAKE_PREFIXES
                .iter()
                .any(|p| note.starts_with(p))
        );
    }
}
