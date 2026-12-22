//! `fw watch`: a read-only view of `fw status`, inbox first. Every action is
//! a request to the conductor, which stays the only writer.
//!
//! Keys: up/down (or j/k) select; Enter focuses the task's pane; `a` answers
//! a need (`fw send`); `s` steers a running crew (`fw send --now`); `p`
//! pauses or resumes; `q` quits.

use std::io::{Write, stdout};
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::{cursor, execute, queue, style, terminal};
use serde_json::Value;

use crate::proto::{Request, call};

const REFRESH: Duration = Duration::from_secs(1);
const PATIENCE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Need,
    Running,
    Done,
}

struct Row {
    kind: Kind,
    task: String,
    text: String,
    paused: bool,
}

/// What the screen shows, from one status answer.
fn rows(status: &Value) -> Vec<Row> {
    let tasks = status["tasks"].as_array().cloned().unwrap_or_default();
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut out = Vec::new();
    for n in status["needs"].as_array().into_iter().flatten() {
        if n["to"] == "you" {
            out.push(Row {
                kind: Kind::Need,
                task: s(&n["from"]),
                text: format!("{} asks: {}", s(&n["from"]), s(&n["question"])),
                paused: false,
            });
        }
    }
    for t in tasks.iter().filter(|t| t["phase"] == "Blocked") {
        out.push(Row {
            kind: Kind::Need,
            task: s(&t["id"]),
            text: format!("{} is blocked (see fw inbox)", s(&t["id"])),
            paused: false,
        });
    }
    for t in &tasks {
        let phase = s(&t["phase"]);
        let kind = match phase.as_str() {
            "Ready" | "Blocked" => continue,
            "Done" => Kind::Done,
            _ => Kind::Running,
        };
        let text = if kind == Kind::Done {
            format!(
                "{:<16} {}:{}",
                s(&t["id"]),
                s(&t["harness"]),
                s(&t["model"])
            )
        } else {
            let slot = t["slot"].as_u64().map_or("-".into(), |n| n.to_string());
            let mut state = phase.to_lowercase();
            if t["parked"] == true {
                let need = status["needs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|n| n["from"] == t["id"]);
                match need {
                    Some(n) => state.push_str(&format!(" (need {})", crate::ops::routing(n))),
                    None => state.push_str(" (waiting on a need)"),
                }
            }
            if t["paused"] == true {
                state.push_str(" (paused)");
            }
            format!(
                "{:<16} slot {:<3} {:<28} {}:{} attempt {}",
                s(&t["id"]),
                slot,
                state,
                s(&t["harness"]),
                s(&t["model"]),
                t["attempts"].as_u64().unwrap_or(0) + 1
            )
        };
        out.push(Row {
            kind,
            task: s(&t["id"]),
            text,
            paused: t["paused"] == true,
        });
    }
    out
}

pub fn run(sock: &Path) -> Result<(), String> {
    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let mut out = stdout();
    let _ = execute!(out, terminal::EnterAlternateScreen, cursor::Hide);
    let res = watch(sock);
    let _ = execute!(out, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    res
}

/// An answer or steer being typed: (task, text, now, the log sequence of
/// the screen it answers).
type Input = (String, String, bool, Option<u64>);

fn watch(sock: &Path) -> Result<(), String> {
    let mut status = Value::Null;
    let mut fetched: Option<Instant> = None;
    let mut sel = 0usize;
    let mut input: Option<Input> = None;
    let mut note = String::new();
    loop {
        if fetched.is_none_or(|f| f.elapsed() >= REFRESH) {
            match call(sock, &Request::Status, PATIENCE) {
                Ok(r) => status = r.data,
                Err(e) => note = e,
            }
            fetched = Some(Instant::now());
        }
        let rows = rows(&status);
        sel = sel.min(rows.len().saturating_sub(1));
        draw(&rows, sel, input.as_ref(), &note).map_err(|e| e.to_string())?;
        if !event::poll(Duration::from_millis(200)).map_err(|e| e.to_string())? {
            continue;
        }
        let Event::Key(key) = event::read().map_err(|e| e.to_string())? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if let Some((task, text, now, seen)) = input.as_mut() {
            match key.code {
                KeyCode::Esc => input = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                KeyCode::Enter => {
                    let req = Request::Send {
                        session: None,
                        to: task.clone(),
                        text: text.clone(),
                        now: *now,
                        seen: *seen,
                    };
                    note = result(call(sock, &req, PATIENCE), "sent");
                    input = None;
                    fetched = None;
                }
                _ => {}
            }
            continue;
        }
        let row = rows.get(sel);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => sel += 1,
            KeyCode::Enter => {
                if let Some(r) = row {
                    let req = Request::Focus {
                        task: r.task.clone(),
                    };
                    note = result(call(sock, &req, PATIENCE), "focused");
                }
            }
            KeyCode::Char('a') => {
                if let Some(r) = row.filter(|r| r.kind == Kind::Need) {
                    input = Some((r.task.clone(), String::new(), false, status["seq"].as_u64()));
                }
            }
            KeyCode::Char('s') => {
                if let Some(r) = row.filter(|r| r.kind == Kind::Running) {
                    input = Some((r.task.clone(), String::new(), true, status["seq"].as_u64()));
                }
            }
            KeyCode::Char('p') => {
                if let Some(r) = row.filter(|r| r.kind == Kind::Running) {
                    let task = r.task.clone();
                    let req = if r.paused {
                        Request::Resume { task }
                    } else {
                        Request::Pause { task }
                    };
                    note = result(call(sock, &req, PATIENCE), "ok");
                    fetched = None;
                }
            }
            _ => {}
        }
    }
}

fn result(r: Result<crate::proto::Response, String>, ok: &str) -> String {
    match r {
        Ok(resp) if resp.ok => ok.to_string(),
        Ok(resp) => resp.error.unwrap_or_default(),
        Err(e) => e,
    }
}

fn draw(rows: &[Row], sel: usize, input: Option<&Input>, note: &str) -> std::io::Result<()> {
    let mut out = stdout();
    queue!(
        out,
        terminal::Clear(terminal::ClearType::All),
        cursor::MoveTo(0, 0)
    )?;
    let mut y = 0u16;
    let mut line = |out: &mut std::io::Stdout, text: &str| -> std::io::Result<()> {
        queue!(out, cursor::MoveTo(0, y), style::Print(text))?;
        y += 1;
        Ok(())
    };
    for (kind, title) in [
        (Kind::Need, "Needs you"),
        (Kind::Running, "Running"),
        (Kind::Done, "Done today"),
    ] {
        line(&mut out, &format!("== {title}"))?;
        let mut any = false;
        for (i, r) in rows.iter().enumerate().filter(|(_, r)| r.kind == kind) {
            let mark = if i == sel { ">" } else { " " };
            line(&mut out, &format!("{mark} {}", r.text))?;
            any = true;
        }
        if !any {
            line(&mut out, "  (none)")?;
        }
        line(&mut out, "")?;
    }
    match input {
        Some((task, text, now, _)) => {
            let verb = if *now { "steer" } else { "answer" };
            line(&mut out, &format!("{verb} {task}: {text}_"))?;
        }
        None => line(
            &mut out,
            "Enter focus  a answer  s steer  p pause/resume  q quit",
        )?,
    }
    line(&mut out, note)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn needs_first_then_running_then_done() {
        let status = json!({
            "tasks": [
                {"id": "a", "phase": "Building", "slot": 0, "harness": "pi", "model": "flash", "attempts": 0, "paused": false, "parked": false},
                {"id": "b", "phase": "Done", "harness": "pi", "model": "flash"},
                {"id": "c", "phase": "Ready"},
                {"id": "d", "phase": "Blocked"}
            ],
            "needs": [{"from": "a", "to": "you", "question": "which store?"}, {"from": "a", "to": "captain", "question": "x"}]
        });
        let r = rows(&status);
        let kinds: Vec<(Kind, &str)> = r.iter().map(|r| (r.kind, r.task.as_str())).collect();
        assert!(
            kinds
                == vec![
                    (Kind::Need, "a"),
                    (Kind::Need, "d"),
                    (Kind::Running, "a"),
                    (Kind::Done, "b")
                ]
        );
        assert!(r[0].text.contains("which store?"));
        assert!(r[2].text.contains("attempt 1"));
    }

    #[test]
    fn a_parked_crew_shows_where_its_need_sits_and_when_it_moves() {
        let status = json!({
            "tasks": [{"id": "a", "phase": "Building", "slot": 0, "harness": "pi", "model": "flash", "attempts": 0, "parked": true}],
            "needs": [{"from": "a", "to": "captain", "rung": "captain", "next": "you", "moves_in_s": 570, "question": "x"}]
        });
        let r = rows(&status);
        assert!(
            r[0].text
                .contains("(need to captain (captain rung; to you in 9m 30s))"),
            "{}",
            r[0].text
        );
        let last = json!({"to": "you", "rung": "you", "next": null, "moves_in_s": null});
        assert_eq!(crate::ops::routing(&last), "to you (last rung)");
    }
}
