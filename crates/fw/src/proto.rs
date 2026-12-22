//! The conductor's socket, `<state>/fw.sock`: one JSON request per line, one
//! JSON response per line. Every verb, worker or operator, is a [`Request`];
//! the conductor thread answers them in order with everything else it does.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use fw_core::tree::Edit;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SOCKET: &str = "fw.sock";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// The brief of a build session (or the review notes of a reviewer).
    Brief {
        session: String,
    },
    /// `fw done --json`: a builder's typed result, or a reviewer's verdict
    /// `{"approve": bool, "agenda": "..."}`.
    Done {
        session: String,
        result: Value,
    },
    Need {
        session: String,
        kind: String,
        contract: Option<String>,
        text: String,
    },
    /// The owner froze a contract it gives at its current head.
    Freeze {
        session: String,
        contract: String,
    },
    /// From a session (a crew, a reviewer or `captain`), or from you when no
    /// session is set. `to` is a task id, `captain` or `you`. `seen`: the log
    /// sequence the sender read; refused when the task changed after it.
    Send {
        session: Option<String>,
        to: String,
        text: String,
        now: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<u64>,
    },
    Inbox {
        session: Option<String>,
    },
    /// `fw amend`, from the captain's session or from you: a task's verify,
    /// `touches` or budget from its next gate on.
    Amend {
        session: Option<String>,
        task: String,
        verify: Option<String>,
        touches: Option<Vec<String>>,
        budget: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<u64>,
    },
    Hook {
        session: String,
        event: String,
        arg: Option<String>,
        payload: Value,
    },
    Exec {
        session: String,
        launch: u64,
        report: ExecReport,
    },
    /// A Weave plan, with goal text per task id.
    Plan {
        text: String,
        goals: BTreeMap<String, String>,
    },
    Status,
    Pause {
        task: String,
    },
    Resume {
        task: String,
    },
    /// Re-run the gates, reviews and proof waiting (and batching held after
    /// an infrastructure failure); refused when they changed after `seen`.
    Retry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<u64>,
    },
    Focus {
        task: String,
    },
    /// Move the reducer's clock forward (need rungs and stalls, in tests).
    Clock {
        advance_ms: u64,
    },
    /// End the conductor; crews keep running and are adopted on restart.
    Stop,
    /// Tree mode, `fw try`: a crew's program (the edits new since its last
    /// one), answered once it lands or comes back. `epoch` is the launch the
    /// session runs as (`FW_EPOCH`); `seq` names the program, so a call
    /// repeated across a conductor restart asks for the same answer.
    Try {
        session: String,
        epoch: u64,
        seq: u64,
        edits: Vec<Edit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calls: Option<u64>,
    },
    /// Tree mode, `fw run`: the command's output on main plus the crew's
    /// program and `edits`, run when the tree is idle; main does not move.
    Run {
        session: String,
        epoch: u64,
        cmd: String,
        edits: Vec<Edit>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecReport {
    Started {
        pid: u32,
    },
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: Value,
}

impl Response {
    pub fn ok(data: Value) -> Self {
        Response {
            ok: true,
            error: None,
            data,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Response {
            ok: false,
            error: Some(msg.into()),
            data: Value::Null,
        }
    }
}

/// Send `req` and read the answer, which may take long (`fw try` waits for
/// its gate). Connecting, and a connection lost before the answer (a
/// conductor restart), are retried until `patience` runs out; a connection
/// that waited a while and then was lost starts the patience over.
pub fn call(sock: &Path, req: &Request, patience: Duration) -> Result<Response, String> {
    let mut deadline = Instant::now() + patience;
    let line = serde_json::to_string(req).expect("requests serialize") + "\n";
    loop {
        let start = Instant::now();
        match try_call(sock, &line) {
            Ok(resp) => return Ok(resp),
            Err((true, _)) if start.elapsed() > Duration::from_secs(1) => {
                deadline = Instant::now() + patience;
            }
            Err((_, e)) if Instant::now() >= deadline => {
                return Err(format!("conductor at {}: {e}", sock.display()));
            }
            Err(_) => {}
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// One attempt; on failure, whether it got as far as connecting.
fn try_call(sock: &Path, line: &str) -> Result<Response, (bool, std::io::Error)> {
    let mut stream = UnixStream::connect(sock).map_err(|e| (false, e))?;
    let answer = (|| {
        stream.write_all(line.as_bytes())?;
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer)?;
        serde_json::from_str(&answer).map_err(std::io::Error::other)
    })();
    answer.map_err(|e| (true, e))
}

/// A request and where its answer goes.
pub type Pending = (Request, Sender<Response>);

/// Accept connections for good, handing each request to `tx`.
pub fn serve(listener: UnixListener, tx: Sender<Pending>) {
    for stream in listener.incoming().flatten() {
        let tx = tx.clone();
        thread::spawn(move || {
            let Ok(read) = stream.try_clone() else { return };
            let mut write = stream;
            for line in BufReader::new(read).lines() {
                let Ok(line) = line else { return };
                let resp = match serde_json::from_str::<Request>(&line) {
                    Ok(req) => {
                        let (rtx, rrx) = mpsc::channel();
                        if tx.send((req, rtx)).is_err() {
                            return;
                        }
                        rrx.recv()
                            .unwrap_or_else(|_| Response::err("conductor stopped"))
                    }
                    Err(e) => Response::err(format!("bad request: {e}")),
                };
                let out = serde_json::to_string(&resp).expect("responses serialize") + "\n";
                if write.write_all(out.as_bytes()).is_err() {
                    return;
                }
            }
        });
    }
}

/// Bind the socket, clearing a stale one; refuses while a conductor answers.
pub fn bind(sock: &Path) -> Result<UnixListener, String> {
    if sock.exists() {
        if UnixStream::connect(sock).is_ok() {
            return Err(format!("a conductor already runs on {}", sock.display()));
        }
        std::fs::remove_file(sock).map_err(|e| e.to_string())?;
    }
    UnixListener::bind(sock).map_err(|e| format!("{}: {e}", sock.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_have_a_stable_wire_shape() {
        let req = Request::Send {
            session: None,
            to: "a".into(),
            text: "hi".into(),
            now: true,
            seen: None,
        };
        let text = serde_json::to_string(&req).unwrap();
        assert_eq!(
            text,
            r#"{"op":"send","session":null,"to":"a","text":"hi","now":true}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), req);
        let seen = Request::Retry { seen: Some(7) };
        let text = serde_json::to_string(&seen).unwrap();
        assert_eq!(text, r#"{"op":"retry","seen":7}"#);
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), seen);
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"op":"retry"}"#).unwrap(),
            Request::Retry { seen: None }
        );
        let exec = Request::Exec {
            session: "s".into(),
            launch: 2,
            report: ExecReport::Started { pid: 9 },
        };
        let text = serde_json::to_string(&exec).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), exec);
    }

    #[test]
    fn round_trip_over_the_socket_and_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join(SOCKET);
        let listener = bind(&sock).unwrap();
        let (tx, rx) = mpsc::channel::<Pending>();
        thread::spawn(move || serve(listener, tx));
        thread::spawn(move || {
            for (req, reply) in rx {
                let _ = reply.send(Response::ok(serde_json::to_value(&req).unwrap()));
            }
        });
        let resp = call(&sock, &Request::Status, Duration::from_secs(5)).unwrap();
        assert_eq!(resp, Response::ok(serde_json::json!({"op": "status"})));
        let mut raw = UnixStream::connect(&sock).unwrap();
        raw.write_all(b"not json\n").unwrap();
        let mut answer = String::new();
        BufReader::new(raw).read_line(&mut answer).unwrap();
        let resp: Response = serde_json::from_str(&answer).unwrap();
        assert!(!resp.ok && resp.error.unwrap().starts_with("bad request"));
        assert!(bind(&sock).is_err(), "a live socket is never taken over");
    }

    #[test]
    fn a_missing_conductor_is_an_error_after_patience() {
        let dir = tempfile::tempdir().unwrap();
        let err = call(
            &dir.path().join(SOCKET),
            &Request::Status,
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.contains("conductor at"));
    }
}
