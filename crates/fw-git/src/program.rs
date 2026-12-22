//! The edit program a crew sends with `fw try`: parse it (text or JSON) and
//! apply it to a tree. Every old text must match exactly one place; the edits
//! that fit are applied and the rest come back with the nearest current text.
//!
//! Text form (`@@ path` blocks, edits in order; `@@ path new` is a whole file):
//!
//! ```text
//! @@ src/lib.rs
//! <<<<
//! old text, exact and unique in the file
//! ====
//! new text
//! >>>>
//! @@ src/new.rs new
//! whole text of a new file
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Component, Path};

use regex_lite::Regex;
use serde::Deserialize;

use crate::Result;

/// One edit: replace `old` (once, exactly) with `new`; `old: None` writes
/// `new` as the whole file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Edit {
    pub path: String,
    #[serde(default)]
    pub old: Option<String>,
    pub new: String,
}

/// How one edit met the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fit {
    Fits,
    /// The old text is not there; the closest lines now, if any look alike.
    Missing {
        nearest: Option<String>,
    },
    /// The old text occurs this many times.
    Ambiguous(usize),
    /// Absolute, `..`, or inside `.git`.
    BadPath,
}

/// Parses the text form, or the JSON form (`[edit, ...]` or
/// `{"edits": [edit, ...]}`) when the text starts with `[` or `{`. Errors
/// name each malformed part; nothing is applied from a program with one.
pub fn parse(src: &str) -> std::result::Result<Vec<Edit>, Vec<String>> {
    let t = src.trim_start();
    if t.starts_with('[') || t.starts_with('{') {
        return parse_json(t).map_err(|e| vec![format!("bad JSON program: {e}")]);
    }
    let (mut out, mut bad) = (Vec::new(), Vec::new());
    let src = format!("\n{src}");
    let mut parts = src.split("\n@@ ");
    if parts.next().is_some_and(|pre| !pre.trim().is_empty()) {
        bad.push("text before the first `@@ path` line".to_owned());
    }
    for part in parts {
        let (head, body) = part.split_once('\n').unwrap_or((part, ""));
        let mut words = head.split_whitespace();
        let path = words.next().unwrap_or_default().to_owned();
        if words.next() == Some("new") {
            let mut new = body.to_owned();
            if !new.is_empty() && !new.ends_with('\n') {
                new.push('\n');
            }
            out.push(Edit {
                path,
                old: None,
                new,
            });
            continue;
        }
        let before = out.len();
        if let Err(e) = blocks(&path, body, &mut out) {
            bad.push(e);
        } else if out.len() == before {
            bad.push(format!("{path}: no <<<< ==== >>>> block found"));
        }
    }
    if out.is_empty() && bad.is_empty() {
        bad.push("no edits found".to_owned());
    }
    if bad.is_empty() { Ok(out) } else { Err(bad) }
}

fn parse_json(src: &str) -> serde_json::Result<Vec<Edit>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Form {
        List(Vec<Edit>),
        Program { edits: Vec<Edit> },
    }
    Ok(match serde_json::from_str(src)? {
        Form::List(e) | Form::Program { edits: e } => e,
    })
}

fn blocks(path: &str, body: &str, out: &mut Vec<Edit>) -> std::result::Result<(), String> {
    // 0: between blocks, 1: in old, 2: in new
    let (mut state, mut old, mut new) = (0, Vec::new(), Vec::new());
    for line in body.lines() {
        match (state, line) {
            (0, "<<<<") => state = 1,
            (0, l) if l.trim().is_empty() => {}
            (0, l) => return Err(format!("{path}: text outside a block: {l:?}")),
            (1, "====") => state = 2,
            (1, l) => old.push(l),
            (2, ">>>>") => {
                out.push(Edit {
                    path: path.to_owned(),
                    old: Some(old.join("\n")),
                    new: new.join("\n"),
                });
                (state, old, new) = (0, Vec::new(), Vec::new());
            }
            (_, l) => new.push(l),
        }
    }
    match state {
        0 => Ok(()),
        _ => Err(format!("{path}: a block is not closed with >>>>")),
    }
}

/// Applies `edits` in order to the files under `tree`, writing every edit
/// that fits; returns one [`Fit`] per edit.
pub fn apply(tree: &Path, edits: &[Edit]) -> Result<Vec<Fit>> {
    let (files, fits) = apply_with(edits, |p| std::fs::read_to_string(tree.join(p)).ok());
    for (path, text) in files {
        let p = tree.join(path);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(p, text)?;
    }
    Ok(fits)
}

/// Applies `edits` in memory over the files `read` gives (None: no such
/// file); returns the changed files and one [`Fit`] per edit.
pub fn apply_with(
    edits: &[Edit],
    read: impl Fn(&str) -> Option<String>,
) -> (BTreeMap<String, String>, Vec<Fit>) {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let fits = edits
        .iter()
        .map(|e| {
            if !safe_path(&e.path) {
                return Fit::BadPath;
            }
            let Some(old) = &e.old else {
                files.insert(e.path.clone(), e.new.clone());
                return Fit::Fits;
            };
            let text = match files.get(&e.path) {
                Some(t) => t.clone(),
                None => read(&e.path).unwrap_or_default(),
            };
            match spot(&text, old) {
                Ok((a, b)) => {
                    files.insert(
                        e.path.clone(),
                        format!("{}{}{}", &text[..a], e.new, &text[b..]),
                    );
                    Fit::Fits
                }
                Err(0) => Fit::Missing {
                    nearest: nearest(&text, old),
                },
                Err(n) => Fit::Ambiguous(n),
            }
        })
        .collect();
    (files, fits)
}

fn safe_path(path: &str) -> bool {
    let p = Path::new(path);
    !path.is_empty()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
        && p.components()
            .next()
            .is_none_or(|c| c.as_os_str() != ".git")
}

/// Where `old` is, once: exactly, else ignoring only indentation (the
/// formatter may have moved it). `Err(n)`: it occurs n times.
fn spot(text: &str, old: &str) -> std::result::Result<(usize, usize), usize> {
    let n = if old.is_empty() {
        0
    } else {
        text.matches(old).count()
    };
    if n == 1 {
        let a = text.find(old).expect("counted once");
        return Ok((a, a + old.len()));
    }
    if n > 1 {
        return Err(n);
    }
    let want: Vec<&str> = old.lines().map(str::trim).collect();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if want.is_empty() || want.len() > lines.len() {
        return Err(0);
    }
    let hits: Vec<usize> = (0..=lines.len() - want.len())
        .filter(|&i| (0..want.len()).all(|k| lines[i + k].trim() == want[k]))
        .collect();
    let [i] = hits[..] else {
        return Err(hits.len());
    };
    let a: usize = lines[..i].iter().map(|l| l.len()).sum();
    let b = a + lines[i..i + want.len()]
        .iter()
        .map(|l| l.len())
        .sum::<usize>();
    Ok((a, b - usize::from(text[..b].ends_with('\n'))))
}

/// The lines around the line of `text` most like the longest line of `old`
/// (character-pair likeness of at least one half).
fn nearest(text: &str, old: &str) -> Option<String> {
    let key = old.lines().max_by_key(|l| l.trim().len())?.trim();
    let lines: Vec<&str> = text.lines().collect();
    let (i, score) = lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i, likeness(key, l.trim())))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    if score < 0.5 {
        return None;
    }
    let n = old.lines().count();
    Some(lines[i.saturating_sub(n)..(i + n + 1).min(lines.len())].join("\n"))
}

fn likeness(a: &str, b: &str) -> f64 {
    let pairs = |s: &str| {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()
    };
    let (pa, mut pb) = (pairs(a), pairs(b));
    if pa.is_empty() || pb.is_empty() {
        return f64::from(u8::from(a == b));
    }
    let total = pa.len() + pb.len();
    let mut common = 0;
    for p in pa {
        if let Some(k) = pb.iter().position(|q| *q == p) {
            pb.swap_remove(k);
            common += 1;
        }
    }
    2.0 * f64::from(common) / total as f64
}

/// The paths `edits` touch that no glob of `claim` covers (`*`, `?` within a
/// path part; `**` across parts).
pub fn outside_claim(edits: &[Edit], claim: &[String]) -> Vec<String> {
    let globs: Vec<Regex> = claim.iter().map(|g| glob(g)).collect();
    let paths: BTreeSet<&str> = edits.iter().map(|e| e.path.as_str()).collect();
    paths
        .into_iter()
        .filter(|p| !globs.iter().any(|g| g.is_match(p)))
        .map(str::to_owned)
        .collect()
}

fn glob(pattern: &str) -> Regex {
    let mut re = String::from("^");
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        let (piece, len) = match c {
            _ if rest.starts_with("**/") => ("(?:.*/)?", 3),
            _ if rest.starts_with("**") => (".*", 2),
            '*' => ("[^/]*", 1),
            '?' => ("[^/]", 1),
            _ => {
                re.push_str(&regex_lite::escape(&c.to_string()));
                rest = &rest[c.len_utf8()..];
                continue;
            }
        };
        re.push_str(piece);
        rest = &rest[len..];
    }
    re.push('$');
    Regex::new(&re).expect("an escaped glob is a valid regex")
}

/// What a crew is told about the edits that did not fit; empty when all did.
pub fn misfits(edits: &[Edit], fits: &[Fit]) -> String {
    let mut out = String::new();
    for (e, fit) in edits.iter().zip(fits) {
        let first = e
            .old
            .as_deref()
            .and_then(|o| o.lines().next())
            .unwrap_or("");
        let _ = match fit {
            Fit::Fits => continue,
            Fit::BadPath => writeln!(out, "{}: not a path inside the repo", e.path),
            Fit::Ambiguous(n) => writeln!(
                out,
                "{}: the old text occurs {n} times, quote more of it: {first:?}",
                e.path
            ),
            Fit::Missing { nearest: None } => {
                writeln!(
                    out,
                    "{}: the old text is not there (nothing like it)",
                    e.path
                )
            }
            Fit::Missing { nearest: Some(n) } => writeln!(
                out,
                "{}: the old text is not there. Nearest now:\n{n}",
                e.path
            ),
        };
        out.push('\n');
    }
    out.trim_end().to_owned()
}
