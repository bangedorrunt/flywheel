//! The conductor's store: SQLite in WAL mode at `<state>/fw.db`. The event
//! log is append-only and is the truth: the reducer's state is the replay of
//! its [`Event`]s, and every mailbox is the replay of its [`Note`]s (each
//! message written, each state it moved to), so a reader rebuilds both from
//! the log alone. The `messages` table is an index of those notes, written in
//! the same transaction. The other tables hold what the log does not: panes,
//! commit shas behind the reducer's handles, gate records, result rows and
//! plans. Only the conductor thread writes. Rows written for an event
//! (`hold`) commit with that event. A narrow API, so the module can move
//! into its own crate unchanged.
//!
//! Tree mode's committer logs its [`Record`]s here too (one log). A record
//! names the conductor process that wrote it, and the store fences: once a
//! newer process opened, every append from an older one is refused.

use std::cell::Cell;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use fw_core::tree::{self, Record};
use fw_core::{Event, Head, MsgId};
use fw_proc::pane::PaneRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

pub type Result<T> = rusqlite::Result<T>;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY, ts INTEGER NOT NULL, json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS results(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, task TEXT NOT NULL,
  attempt INTEGER NOT NULL, harness TEXT NOT NULL, model TEXT NOT NULL, effort TEXT NOT NULL,
  tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL, outcome TEXT NOT NULL,
  verify_cmd TEXT NOT NULL, exit INTEGER, head TEXT NOT NULL, main TEXT NOT NULL,
  secs REAL NOT NULL, reason TEXT NOT NULL, tail TEXT NOT NULL DEFAULT '',
  changed TEXT NOT NULL DEFAULT '[]', log TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS messages(id INTEGER PRIMARY KEY, "from" TEXT NOT NULL, "to" TEXT NOT NULL,
  body TEXT NOT NULL, state TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS panes(task TEXT NOT NULL, role TEXT NOT NULL, session TEXT NOT NULL,
  launch INTEGER NOT NULL, slot INTEGER NOT NULL, backend TEXT, ref TEXT, pid INTEGER,
  harness TEXT NOT NULL, model TEXT NOT NULL, exited INTEGER NOT NULL, started INTEGER NOT NULL,
  tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL, native TEXT, PRIMARY KEY(task, role));
CREATE TABLE IF NOT EXISTS sha_map(handle INTEGER PRIMARY KEY, sha TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS next_gen(generation INTEGER PRIMARY KEY, sha TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS gates(task TEXT NOT NULL, head INTEGER NOT NULL, generation INTEGER NOT NULL,
  sha TEXT NOT NULL, base TEXT NOT NULL, pass INTEGER NOT NULL, reason TEXT NOT NULL, exit INTEGER,
  secs REAL NOT NULL, tail TEXT NOT NULL, ts INTEGER NOT NULL, PRIMARY KEY(task, head, generation));
CREATE TABLE IF NOT EXISTS plans(id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, text TEXT NOT NULL,
  goals TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS fence(id INTEGER PRIMARY KEY CHECK (id = 1), process INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tree_gates(id INTEGER PRIMARY KEY, grp INTEGER NOT NULL, sha TEXT NOT NULL,
  base TEXT NOT NULL, pass INTEGER NOT NULL, reason TEXT NOT NULL, secs REAL NOT NULL,
  tail TEXT NOT NULL, ts INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS packs(name TEXT PRIMARY KEY, tasks TEXT NOT NULL);
"#;

/// Columns added after a table's first release: (table, column, declaration).
/// A store opened from an older release gains them, empty.
const ADDED: &[(&str, &str, &str)] = &[
    ("results", "tail", "TEXT NOT NULL DEFAULT ''"),
    ("results", "changed", "TEXT NOT NULL DEFAULT '[]'"),
    ("results", "log", "TEXT NOT NULL DEFAULT ''"),
    ("results", "grp", "INTEGER"),
    ("results", "calls", "INTEGER"),
    ("panes", "native", "TEXT"),
    ("panes", "calls", "INTEGER NOT NULL DEFAULT 0"),
];

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn now_i() -> i64 {
    i64::try_from(now_ms()).unwrap_or(i64::MAX)
}

/// A log entry the reducer does not read. Its variant names never clash
/// with [`Event`]'s, so an [`Entry`] reads back as what was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Note {
    /// A message was written.
    Mail {
        id: MsgId,
        from: String,
        to: String,
        body: String,
        state: String,
    },
    /// A message moved to `state`.
    MailState { id: MsgId, state: String },
    /// A session finished a tool call (`fw hook tool-end`).
    ToolEnd {
        task: String,
        session: String,
        tool: Option<String>,
    },
}

/// A committer record as the log holds it: `{"tree": record}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub tree: Record,
}

/// One entry of the event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Entry {
    Note(Note),
    Event(Event),
    Tree(TreeEntry),
}

/// Every mailbox as the notes in `entries` (oldest first) build it: what
/// any reader of the log does (the tests prove the index matches).
#[cfg(test)]
pub fn mailboxes<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<Message> {
    let mut out: std::collections::BTreeMap<MsgId, Message> = Default::default();
    for e in entries {
        match e {
            Entry::Note(Note::Mail {
                id,
                from,
                to,
                body,
                state,
            }) => {
                let m = Message {
                    id: *id,
                    from: from.clone(),
                    to: to.clone(),
                    body: body.clone(),
                    state: state.clone(),
                };
                out.insert(*id, m);
            }
            Entry::Note(Note::MailState { id, state }) => {
                if let Some(m) = out.get_mut(id) {
                    m.state.clone_from(state);
                }
            }
            Entry::Note(Note::ToolEnd { .. }) | Entry::Event(_) | Entry::Tree(_) => {}
        }
    }
    out.into_values().collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub id: MsgId,
    pub from: String,
    pub to: String,
    pub body: String,
    pub state: String,
}

/// What a session spent, from its hooks (and a crew's own `fw done`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// Model calls its hooks counted (none for a harness that counts none).
    pub calls: u64,
}

impl Spent {
    pub fn add(&mut self, o: Spent) {
        self.tokens_in += o.tokens_in;
        self.tokens_out += o.tokens_out;
        self.calls += o.calls;
    }

    pub fn is_empty(&self) -> bool {
        *self == Spent::default()
    }

    /// The `calls` of a result row: unknown when no hook counted any.
    pub fn calls(&self) -> Option<u64> {
        (self.calls > 0).then_some(self.calls)
    }
}

/// The pane of a task's build or review session, one row per (task, role);
/// each launch replaces it and bumps `launch`. It also carries the running
/// attempt's start and what it spent until a result row takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub task: String,
    pub role: String,
    pub session: String,
    pub launch: u64,
    pub slot: usize,
    pub pane: Option<PaneRef>,
    /// The harness pid (its process group), from the `fw exec` report.
    pub pid: Option<u32>,
    pub harness: String,
    pub model: String,
    pub exited: bool,
    pub started_ms: u64,
    pub spent: Spent,
    /// The harness's own session id, for a harness that names its sessions
    /// (opencode): reported by its hooks, passed back on a resume.
    pub native: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GateRow {
    pub task: String,
    pub head: Head,
    pub generation: Head,
    /// The commit gated: the task's head rebased onto `base`.
    pub sha: String,
    pub base: String,
    pub pass: bool,
    pub reason: String,
    pub exit: Option<i32>,
    pub secs: f64,
    pub tail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResultRow {
    pub task: String,
    pub attempt: u32,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub outcome: String,
    pub verify_cmd: String,
    pub exit: Option<i32>,
    pub head: String,
    pub main: String,
    pub secs: f64,
    pub reason: String,
    /// The last lines of the output that decided it.
    pub tail: String,
    /// Files its verify changed (the gate put them back).
    pub changed: Vec<String>,
    /// The log file with the whole output, if one was written.
    pub log: String,
    /// Tree mode: the group the program was gated in.
    pub group: Option<u64>,
    /// Model calls its session's hooks counted for it.
    pub calls: Option<u64>,
}

/// One gate of a group in tree mode: the composed tree and its base (main).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeGateRow {
    pub group: u64,
    pub sha: String,
    pub base: String,
    pub pass: bool,
    pub reason: String,
    pub secs: f64,
    pub tail: String,
}

pub struct Store {
    conn: Connection,
    /// The conductor process this store writes for once it opened the
    /// committer; 0 when it never did (unfenced).
    process: Cell<u64>,
}

fn handle(v: i64) -> Head {
    Head::try_from(v).unwrap_or(Head::MAX)
}

fn u(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn i(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        for (table, column, decl) in ADDED {
            let has = conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"
                ))?
                .exists([column])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
            }
        }
        Ok(Store {
            conn,
            process: Cell::new(0),
        })
    }

    /// Opens an existing store to read only (`fw events`), beside a running
    /// conductor.
    pub fn open_read(path: &Path) -> Result<Store> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Store {
            conn,
            process: Cell::new(0),
        })
    }

    /// Holds the writes that follow for the next `append`, which commits
    /// them with its event: a kill between a row and the event that accounts
    /// for it keeps both or neither. Notes do not end the hold.
    pub fn hold(&self) -> Result<()> {
        if self.conn.is_autocommit() {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
        }
        Ok(())
    }

    /// Commits held writes.
    pub fn release(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    /// Runs `f` as one transaction, or inside the held one.
    fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f();
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let v = f()?;
        tx.commit()?;
        Ok(v)
    }

    /// Appends a reducer event and commits held writes with it; returns its
    /// sequence number.
    pub fn append(&self, ev: &Event) -> Result<u64> {
        let seq = self.log(&serde_json::to_string(ev).expect("events serialize"))?;
        self.release()?;
        Ok(seq)
    }

    /// Appends a note the reducer does not read; returns its sequence number.
    pub fn note(&self, n: &Note) -> Result<u64> {
        self.log(&serde_json::to_string(n).expect("notes serialize"))
    }

    fn log(&self, json: &str) -> Result<u64> {
        self.atomic(|| {
            let mine = self.process.get();
            if mine > 0 {
                let newest = self.fence()?;
                if newest != mine {
                    return Err(fenced(mine, newest));
                }
            }
            self.conn.execute(
                "INSERT INTO events(ts, json) VALUES (?1, ?2)",
                params![now_i(), json],
            )?;
            Ok(u(self.conn.last_insert_rowid()))
        })
    }

    /// The newest conductor process that opened the committer (0: none).
    fn fence(&self) -> Result<u64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(process), 0) FROM fence", [], |r| {
                r.get(0)
            })
            .map(u)
    }

    /// Appends a committer record and commits held writes with it. An
    /// `Opened` makes its process the newest and this store's; any other
    /// record must come from the newest. `None`: refused, a newer process
    /// owns the store.
    pub fn append_tree(&self, r: &Record) -> Result<Option<u64>> {
        let seq = self.atomic(|| {
            let newest = self.fence()?;
            let ok = match r.event {
                tree::Event::Opened => r.by > newest,
                _ => r.by == newest && newest > 0,
            };
            if !ok {
                return Ok(None);
            }
            if r.event == tree::Event::Opened {
                self.conn.execute(
                    "INSERT OR REPLACE INTO fence(id, process) VALUES (1, ?1)",
                    [i(r.by)],
                )?;
                self.process.set(r.by);
            }
            let entry = TreeEntry { tree: r.clone() };
            self.log(&serde_json::to_string(&entry).expect("records serialize"))
                .map(Some)
        })?;
        self.release()?;
        Ok(seq)
    }

    /// The committer's records, oldest first.
    pub fn tree_records(&self) -> Result<Vec<Record>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter_map(|(_, e)| match e {
                Entry::Tree(t) => Some(t.tree),
                _ => None,
            })
            .collect())
    }

    /// The last sequence number written (0 for an empty log).
    pub fn seq(&self) -> Result<u64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
            .map(u)
    }

    /// Entries after sequence `after`, oldest first: (seq, ms, entry as
    /// written).
    pub fn raw_since(&self, after: u64) -> Result<Vec<(u64, u64, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT seq, ts, json FROM events WHERE seq > ?1 ORDER BY seq")?;
        let rows = stmt.query_map([i(after)], |r| {
            Ok((u(r.get(0)?), u(r.get(1)?), r.get::<_, String>(2)?))
        })?;
        rows.collect()
    }

    /// The whole log with sequence numbers.
    pub fn entries(&self) -> Result<Vec<(u64, Entry)>> {
        self.raw_since(0)?
            .into_iter()
            .map(|(seq, _, json)| {
                serde_json::from_str(&json).map(|e| (seq, e)).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })
            })
            .collect()
    }

    /// The reducer's events with their sequence numbers.
    pub fn events(&self) -> Result<Vec<(u64, Event)>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter_map(|(seq, e)| match e {
                Entry::Event(ev) => Some((seq, ev)),
                Entry::Note(_) | Entry::Tree(_) => None,
            })
            .collect())
    }

    /// Writes a message: its log note and its index row, at once.
    pub fn add_message(&self, from: &str, to: &str, body: &str, state: &str) -> Result<MsgId> {
        self.atomic(|| {
            self.conn.execute(
                r#"INSERT INTO messages("from", "to", body, state) VALUES (?1, ?2, ?3, ?4)"#,
                params![from, to, body, state],
            )?;
            let id = u(self.conn.last_insert_rowid());
            self.note(&Note::Mail {
                id,
                from: from.into(),
                to: to.into(),
                body: body.into(),
                state: state.into(),
            })?;
            Ok(id)
        })
    }

    /// Every message in the index, oldest first.
    #[cfg(test)]
    pub fn messages(&self) -> Result<Vec<Message>> {
        let mut stmt = self
            .conn
            .prepare(r#"SELECT id, "from", "to", body, state FROM messages ORDER BY id"#)?;
        let rows = stmt.query_map([], message_row)?;
        rows.collect()
    }

    pub fn message(&self, id: MsgId) -> Result<Option<Message>> {
        self.conn
            .query_row(
                r#"SELECT id, "from", "to", body, state FROM messages WHERE id = ?1"#,
                [i(id)],
                message_row,
            )
            .optional()
    }

    pub fn set_message_state(&self, id: MsgId, state: &str) -> Result<()> {
        self.atomic(|| {
            self.conn.execute(
                "UPDATE messages SET state = ?2 WHERE id = ?1",
                params![i(id), state],
            )?;
            self.note(&Note::MailState {
                id,
                state: state.into(),
            })?;
            Ok(())
        })
    }

    /// Messages to `to` in one of `states`, oldest first.
    pub fn messages_to(&self, to: &str, states: &[&str]) -> Result<Vec<Message>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT id, "from", "to", body, state FROM messages WHERE "to" = ?1 ORDER BY id"#,
        )?;
        let rows = stmt.query_map([to], message_row)?;
        let mut out = Vec::new();
        for m in rows {
            let m = m?;
            if states.contains(&m.state.as_str()) {
                out.push(m);
            }
        }
        Ok(out)
    }

    pub fn put_pane(&self, p: &Pane) -> Result<()> {
        let backend = p.pane.as_ref().map(|r| match r {
            PaneRef::Tmux { .. } => "tmux",
            PaneRef::Rex { .. } => "rex",
            PaneRef::Headless { .. } => "headless",
        });
        let pane = p
            .pane
            .as_ref()
            .map(|r| serde_json::to_string(r).expect("pane refs serialize"));
        self.conn.execute(
            "INSERT OR REPLACE INTO panes(task, role, session, launch, slot, backend, ref, pid, \
             harness, model, exited, started, tokens_in, tokens_out, native, calls) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                p.task,
                p.role,
                p.session,
                i(p.launch),
                i(p.slot as u64),
                backend,
                pane,
                p.pid,
                p.harness,
                p.model,
                p.exited,
                i(p.started_ms),
                i(p.spent.tokens_in),
                i(p.spent.tokens_out),
                p.native,
                i(p.spent.calls)
            ],
        )?;
        Ok(())
    }

    pub fn panes(&self) -> Result<Vec<Pane>> {
        let mut stmt = self.conn.prepare(
            "SELECT task, role, session, launch, slot, ref, pid, harness, model, exited, started, \
             tokens_in, tokens_out, native, calls FROM panes",
        )?;
        let rows = stmt.query_map([], |r| {
            let pane: Option<String> = r.get(5)?;
            Ok(Pane {
                task: r.get(0)?,
                role: r.get(1)?,
                session: r.get(2)?,
                launch: r.get::<_, i64>(3)?.try_into().unwrap_or(0),
                slot: r.get::<_, i64>(4)?.try_into().unwrap_or(0),
                pane: pane.and_then(|j| serde_json::from_str(&j).ok()),
                pid: r.get(6)?,
                harness: r.get(7)?,
                model: r.get(8)?,
                exited: r.get(9)?,
                started_ms: u(r.get(10)?),
                spent: Spent {
                    tokens_in: u(r.get(11)?),
                    tokens_out: u(r.get(12)?),
                    calls: u(r.get(14)?),
                },
                native: r.get(13)?,
            })
        })?;
        rows.collect()
    }

    /// The handle for `sha`, allocated on first sight (handles start at 1).
    pub fn head(&self, sha: &str) -> Result<Head> {
        self.conn
            .execute("INSERT OR IGNORE INTO sha_map(sha) VALUES (?1)", [sha])?;
        self.conn
            .query_row("SELECT handle FROM sha_map WHERE sha = ?1", [sha], |r| {
                r.get(0)
            })
            .map(handle)
    }

    pub fn sha(&self, head: Head) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT sha FROM sha_map WHERE handle = ?1",
                [i64::from(head)],
                |r| r.get(0),
            )
            .optional()
    }

    /// The `fw/next` commit of a generation.
    pub fn set_next(&self, generation: Head, sha: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO next_gen(generation, sha) VALUES (?1, ?2)",
            params![i64::from(generation), sha],
        )?;
        Ok(())
    }

    pub fn next(&self, generation: Head) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT sha FROM next_gen WHERE generation = ?1",
                [i64::from(generation)],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn put_gate(&self, g: &GateRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO gates(task, head, generation, sha, base, pass, reason, exit, secs, \
             tail, ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                g.task,
                i64::from(g.head),
                i64::from(g.generation),
                g.sha,
                g.base,
                g.pass,
                g.reason,
                g.exit,
                g.secs,
                g.tail,
                now_i()
            ],
        )?;
        Ok(())
    }

    pub fn gate(&self, task: &str, head: Head, generation: Head) -> Result<Option<GateRow>> {
        self.conn
            .query_row(
                &format!("{GATE_SELECT} WHERE task = ?1 AND head = ?2 AND generation = ?3"),
                params![task, i64::from(head), i64::from(generation)],
                gate_row,
            )
            .optional()
    }

    /// Returns the row's id.
    pub fn add_result(&self, r: &ResultRow) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO results(ts, task, attempt, harness, model, effort, tokens_in, tokens_out, \
             outcome, verify_cmd, exit, head, main, secs, reason, tail, changed, log, grp, calls) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
             ?19, ?20)",
            params![
                now_i(),
                r.task,
                r.attempt,
                r.harness,
                r.model,
                r.effort,
                i(r.tokens_in),
                i(r.tokens_out),
                r.outcome,
                r.verify_cmd,
                r.exit,
                r.head,
                r.main,
                r.secs,
                r.reason,
                r.tail,
                serde_json::to_string(&r.changed).expect("strings serialize"),
                r.log,
                r.group.map(i),
                r.calls.map(i)
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Add what a session spent to a result row already written.
    pub fn add_to_result(&self, id: i64, s: Spent) -> Result<()> {
        self.conn.execute(
            "UPDATE results SET tokens_in = tokens_in + ?1, tokens_out = tokens_out + ?2, \
             calls = CASE WHEN ?3 > 0 THEN COALESCE(calls, 0) + ?3 ELSE calls END WHERE id = ?4",
            params![i(s.tokens_in), i(s.tokens_out), i(s.calls), id],
        )?;
        Ok(())
    }

    pub fn results(&self) -> Result<Vec<ResultRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT task, attempt, harness, model, effort, tokens_in, tokens_out, outcome, \
             verify_cmd, exit, head, main, secs, reason, tail, changed, log, grp, calls FROM results \
             ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ResultRow {
                task: r.get(0)?,
                attempt: r.get(1)?,
                harness: r.get(2)?,
                model: r.get(3)?,
                effort: r.get(4)?,
                tokens_in: r.get::<_, i64>(5)?.try_into().unwrap_or(0),
                tokens_out: r.get::<_, i64>(6)?.try_into().unwrap_or(0),
                outcome: r.get(7)?,
                verify_cmd: r.get(8)?,
                exit: r.get(9)?,
                head: r.get(10)?,
                main: r.get(11)?,
                secs: r.get(12)?,
                reason: r.get(13)?,
                tail: r.get(14)?,
                changed: serde_json::from_str(&r.get::<_, String>(15)?).unwrap_or_default(),
                log: r.get(16)?,
                group: r.get::<_, Option<i64>>(17)?.map(u),
                calls: r.get::<_, Option<i64>>(18)?.map(u),
            })
        })?;
        rows.collect()
    }

    /// A plan as submitted, with the goal text per task id (JSON object).
    pub fn add_plan(&self, text: &str, goals: &serde_json::Value) -> Result<()> {
        self.conn.execute(
            "INSERT INTO plans(ts, text, goals) VALUES (?1, ?2, ?3)",
            params![now_i(), text, goals.to_string()],
        )?;
        Ok(())
    }

    /// Every plan's text, oldest first.
    pub fn plan_texts(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT text FROM plans ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    pub fn put_tree_gate(&self, g: &TreeGateRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO tree_gates(grp, sha, base, pass, reason, secs, tail, ts) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                i(g.group),
                g.sha,
                g.base,
                g.pass,
                g.reason,
                g.secs,
                g.tail,
                now_i()
            ],
        )?;
        Ok(())
    }

    /// A tree session: its name and its tasks (as the brief lists them).
    pub fn put_pack(&self, name: &str, tasks: &serde_json::Value) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO packs(name, tasks) VALUES (?1, ?2)",
            params![name, tasks.to_string()],
        )?;
        Ok(())
    }

    pub fn packs(&self) -> Result<Vec<(String, serde_json::Value)>> {
        let mut stmt = self.conn.prepare("SELECT name, tasks FROM packs")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (name, tasks) = row?;
            Ok((name, serde_json::from_str(&tasks).unwrap_or_default()))
        })
        .collect()
    }

    pub fn plan_goals(&self) -> Result<Vec<serde_json::Value>> {
        let mut stmt = self.conn.prepare("SELECT goals FROM plans ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|g| Ok(serde_json::from_str(&g?).unwrap_or_default()))
            .collect()
    }
}

/// The refusal of an append from process `mine` once `newest` opened.
fn fenced(mine: u64, newest: u64) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(
        format!("fenced: conductor process {newest} owns the store, not this one ({mine})").into(),
    )
}

const GATE_SELECT: &str =
    "SELECT task, head, generation, sha, base, pass, reason, exit, secs, tail FROM gates";

fn gate_row(r: &Row) -> Result<GateRow> {
    Ok(GateRow {
        task: r.get(0)?,
        head: handle(r.get(1)?),
        generation: handle(r.get(2)?),
        sha: r.get(3)?,
        base: r.get(4)?,
        pass: r.get(5)?,
        reason: r.get(6)?,
        exit: r.get(7)?,
        secs: r.get(8)?,
        tail: r.get(9)?,
    })
}

fn message_row(r: &Row) -> Result<Message> {
    Ok(Message {
        id: r.get::<_, i64>(0)?.try_into().unwrap_or(0),
        from: r.get(1)?,
        to: r.get(2)?,
        body: r.get(3)?,
        state: r.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fw_core::{State, TaskSpec, step};

    fn spec(id: &str, path: &str) -> TaskSpec {
        TaskSpec {
            id: id.into(),
            touches: vec![path.into()],
            paths: [path.to_string()].into(),
            verify: Some("true".into()),
            budget: 3,
            ..TaskSpec::default()
        }
    }

    #[test]
    fn replay_rebuilds_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fw.db");
        let events = vec![
            Event::Tick { now_ms: 1_000 },
            Event::PlanAdded {
                tasks: vec![spec("a", "a.rs"), spec("b", "b.rs"), spec("c", "a.rs")],
            },
            Event::TurnDone {
                task: 0,
                head: 1,
                returns: Some(serde_json::json!({"summary": "a"})),
            },
            Event::ProcessExited { task: 0 },
            Event::Send {
                from: fw_core::Party::Captain,
                to: 1,
                msg: 7,
                now: false,
            },
            Event::GateResult {
                task: 0,
                head: 1,
                main: 0,
                pass: false,
            },
            Event::Pause { task: 1 },
            Event::Tick { now_ms: 2_000 },
        ];
        let mut live = State::new(2, 1, 1);
        {
            let store = Store::open(&path).unwrap();
            for ev in &events {
                store.append(ev).unwrap();
                live = step(live, ev).0;
            }
        }
        let store = Store::open(&path).unwrap();
        let replayed = store
            .events()
            .unwrap()
            .iter()
            .fold(State::new(2, 1, 1), |s, (_, ev)| step(s, ev).0);
        assert_eq!(replayed, live);
        let logged: Vec<Event> = store.events().unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(logged, events);
        assert_eq!(live.tasks[0].attempts, 1);
    }

    /// Events written before the log carried notes, or before a field
    /// became optional, still read and replay.
    #[test]
    fn an_older_log_replays() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("fw.db")).unwrap();
        let spec = serde_json::to_string(&spec("a", "a.rs")).unwrap();
        let old = [
            format!(r#"{{"PlanAdded":{{"tasks":[{spec}]}}}}"#),
            r#"{"Amend":{"task":0,"change":{"verify":null,"touches":null,"budget":5},"from":"You","msg":1}}"#.into(),
            r#"{"Send":{"from":"You","to":0,"msg":2,"now":false}}"#.into(),
            r#"{"BatchResult":{"upto":1,"generation":5,"pass":false,"culprit":0}}"#.into(),
            r#"{"Restart":{"running":[0]}}"#.into(),
        ];
        for json in &old {
            store.log(json).unwrap();
        }
        let events = store.events().unwrap();
        assert_eq!(events.len(), old.len());
        assert!(matches!(
            events[3].1,
            Event::BatchResult {
                culprit: Some(0),
                ..
            }
        ));
        let s = events
            .iter()
            .fold(State::new(2, 1, 1), |s, (_, ev)| step(s, ev).0);
        assert_eq!(s.specs[0].budget, 5);
    }

    /// A store from before a column existed gains it, and its rows read.
    #[test]
    fn an_older_store_gains_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fw.db");
        let old = Connection::open(&path).unwrap();
        let schema = ADDED
            .iter()
            .fold(SCHEMA.to_string(), |s, (_, column, decl)| {
                s.replace(&format!(", {column} {decl}"), "")
            });
        old.execute_batch(&schema).unwrap();
        old.execute(
            "INSERT INTO results(ts, task, attempt, harness, model, effort, tokens_in, tokens_out, \
             outcome, verify_cmd, exit, head, main, secs, reason) \
             VALUES (1, 'a', 1, 'stub', 'm', '', 0, 0, 'red', 'true', 1, '', '', 0.5, 'r')",
            [],
        )
        .unwrap();
        drop(old);
        let store = Store::open(&path).unwrap();
        let rows = store.results().unwrap();
        assert_eq!(
            (rows[0].outcome.as_str(), rows[0].tail.as_str()),
            ("red", "")
        );
        assert!(rows[0].changed.is_empty());
    }

    /// A newer conductor's `Opened` fences every older one: its records,
    /// events and notes are refused; the log replays to the newer state.
    #[test]
    fn an_older_conductor_is_fenced_at_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fw.db");
        let (old, new) = (Store::open(&path).unwrap(), Store::open(&path).unwrap());
        let rec = |by, event| Record { by, event };
        let launch = tree::Event::Launch { crew: 0 };
        assert_eq!(
            old.append_tree(&rec(1, tree::Event::Opened)).unwrap(),
            Some(1)
        );
        assert!(old.append_tree(&rec(1, launch.clone())).unwrap().is_some());
        old.append(&Event::Tick { now_ms: 1 }).unwrap();
        // Not newer: refused, changing nothing.
        assert_eq!(new.append_tree(&rec(1, tree::Event::Opened)).unwrap(), None);
        assert!(
            new.append_tree(&rec(2, tree::Event::Opened))
                .unwrap()
                .is_some()
        );
        assert_eq!(old.append_tree(&rec(1, launch.clone())).unwrap(), None);
        let err = old.append(&Event::Tick { now_ms: 2 }).unwrap_err();
        assert!(err.to_string().contains("fenced"), "{err}");
        assert!(old.add_message("fw", "captain", "late", "new").is_err());
        assert!(new.append_tree(&rec(2, launch)).unwrap().is_some());
        let records = new.tree_records().unwrap();
        assert_eq!(records.len(), 4);
        let s = records
            .iter()
            .fold(tree::State::default(), |s, r| tree::step(s, r).0);
        assert_eq!((s.process, s.epoch(0)), (2, 2));
        assert_eq!(new.events().unwrap().len(), 1);
    }

    #[test]
    fn tables_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("fw.db")).unwrap();
        let h = store.head("abc").unwrap();
        assert_eq!(h, 1);
        assert_eq!(store.head("abc").unwrap(), 1);
        assert_eq!(store.head("def").unwrap(), 2);
        assert_eq!(store.sha(2).unwrap().as_deref(), Some("def"));
        let m = store.add_message("you", "a", "hi", "queued").unwrap();
        store.set_message_state(m, "deliver").unwrap();
        assert_eq!(store.messages_to("a", &["deliver"]).unwrap()[0].body, "hi");
        assert!(store.messages_to("a", &["queued"]).unwrap().is_empty());
        store.append(&Event::Tick { now_ms: 1 }).unwrap();
        let n = store.add_message("fw", "captain", "notice", "new").unwrap();
        store.set_message_state(n, "read").unwrap();
        // The log alone rebuilds the mailboxes, exactly.
        let entries: Vec<Entry> = store.entries().unwrap().into_iter().map(|e| e.1).collect();
        assert_eq!(mailboxes(&entries), store.messages().unwrap());
        assert_eq!(store.events().unwrap(), [(3, Event::Tick { now_ms: 1 })]);
        let pane = Pane {
            task: "a".into(),
            role: "build".into(),
            session: "s".into(),
            launch: 1,
            slot: 1,
            pane: Some(PaneRef::Headless { pid: 42 }),
            pid: Some(43),
            harness: "stub".into(),
            model: "m".into(),
            exited: false,
            started_ms: 5,
            spent: Spent {
                tokens_in: 1,
                tokens_out: 2,
                calls: 3,
            },
            native: Some("ses_1".into()),
        };
        store.put_pane(&pane).unwrap();
        assert_eq!(store.panes().unwrap(), vec![pane]);
        store.set_next(0, "abc").unwrap();
        assert_eq!(store.next(0).unwrap().as_deref(), Some("abc"));
        let gate = GateRow {
            task: "a".into(),
            head: 1,
            generation: 0,
            sha: "s1".into(),
            base: "abc".into(),
            pass: true,
            reason: String::new(),
            exit: Some(0),
            secs: 1.5,
            tail: "ok".into(),
        };
        store.put_gate(&gate).unwrap();
        assert_eq!(store.gate("a", 1, 0).unwrap(), Some(gate));
    }
}
