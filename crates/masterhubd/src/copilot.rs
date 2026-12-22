//! Agent sessions in VS Code's own chat (its Copilot harness, whatever the model: Copilot,
//! LiteLLM, a custom endpoint). The harness keeps each session in
//! `~/.copilot/session-state/<id>/` (`$COPILOT_HOME/session-state`): `events.jsonl`, appended
//! as the session runs, and `inuse.<pid>.lock` while a process has it open. VS Code keeps the
//! chat's title in its `agent-host.db`, with the harness's session id (`sdkSessionId`).
//!
//! A session is working between `assistant.turn_start` and `assistant.turn_end`, and waits for
//! you while a `permission.requested` has had no `permission.completed` for [`ASKING`]:
//! VS Code answers the requests its rules allow within a tenth of a second.
//!
//! Not a documented format: lines that do not parse are skipped, and if VS Code changes it the
//! sessions just stop appearing. See `docs/plans/vscode-chat-sessions.md`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use masterhub_core::ipc::Status;
use serde::Deserialize;

use crate::claude::SessionFile;

/// A request still open after this long waits for you.
const ASKING: Duration = Duration::from_millis(500);
/// How much of a session's log is read when it is first seen; the logs grow to tens of MB.
const FIRST_READ: u64 = 4 << 20;
/// How often the titles are read again.
const TITLES_EVERY: Duration = Duration::from_secs(10);
/// `SessionFile::entrypoint` of these sessions.
pub const ENTRYPOINT: &str = "copilot-vscode";

/// One open session.
#[derive(Debug, Clone, PartialEq)]
pub struct CopilotSession {
    /// `copilot:<id>`.
    pub source: String,
    pub status: Status,
    /// The process that has it open (the harness's runtime, under VS Code).
    pub pid: u32,
    /// Name, folder and id, in the shape the session keys use.
    pub file: SessionFile,
    /// What it asks to do while it waits ("Shell cargo test"), else `None`.
    pub asks: Option<String>,
}

#[derive(Default)]
pub struct CopilotSessions {
    logs: HashMap<String, Log>,
    titles: HashMap<String, String>,
    titles_read: Option<Instant>,
}

impl CopilotSessions {
    /// The sessions a process has open, with their status now.
    pub fn open(&mut self) -> Vec<CopilotSession> {
        let Some(dir) = state_dir() else { return Vec::new() };
        let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
        let now_ms = jiff::Timestamp::now().as_millisecond();
        let mut open = Vec::new();
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            // The id ends up in a source name and a path.
            if !valid_id(&id) {
                continue;
            }
            let Some(pid) = holder(&entry.path()) else { continue };
            let log = self.logs.entry(id.clone()).or_default();
            log.update(&entry.path().join("events.jsonl"));
            if log.ended {
                continue;
            }
            open.push((id, pid));
        }
        self.logs.retain(|id, _| open.iter().any(|(o, _)| o == id));
        if !open.is_empty() && self.titles_read.is_none_or(|t| t.elapsed() >= TITLES_EVERY) {
            self.titles = titles().unwrap_or_else(|e| {
                log::debug!("VS Code chat titles: {e:#}");
                std::mem::take(&mut self.titles)
            });
            self.titles_read = Some(Instant::now());
        }
        open.into_iter()
            .map(|(id, pid)| {
                let log = &self.logs[&id];
                let asking = log.asking(now_ms);
                let status = if asking.is_some() {
                    Status::Attention
                } else if log.in_turn {
                    Status::Working
                } else {
                    Status::Ready
                };
                let file = SessionFile {
                    pid: Some(pid),
                    name: self.titles.get(&id).cloned(),
                    cwd: log.cwd.clone(),
                    entrypoint: Some(ENTRYPOINT.into()),
                    session_id: Some(id.clone()),
                    ..Default::default()
                };
                CopilotSession { source: format!("copilot:{id}"), status, pid, file, asks: asking.map(str::to_owned) }
            })
            .collect()
    }
}

/// `$COPILOT_HOME/session-state`, else `~/.copilot/session-state`.
fn state_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("COPILOT_HOME") {
        return Some(PathBuf::from(d).join("session-state"));
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join(".copilot").join("session-state"))
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The live process that holds the session open (`inuse.<pid>.lock`).
fn holder(dir: &Path) -> Option<u32> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name();
        let pid: u32 = name.to_str()?.strip_prefix("inuse.")?.strip_suffix(".lock")?.parse().ok()?;
        crate::controller::process_alive(pid).then_some(pid)
    })
}

/// What a session's log says so far, read a little more on every tick.
#[derive(Debug, Default)]
struct Log {
    /// Where the next read starts; `None` before the first read.
    offset: Option<u64>,
    /// The start of a line not finished yet.
    partial: Vec<u8>,
    in_turn: bool,
    /// Open permission requests: id → (when, in ms since the epoch; what it asks).
    pending: HashMap<String, (i64, String)>,
    cwd: Option<PathBuf>,
    /// Shut down without being resumed.
    ended: bool,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    data: serde_json::Value,
}

impl Log {
    fn update(&mut self, path: &Path) {
        let Ok(mut f) = File::open(path) else { return };
        let Ok(len) = f.metadata().map(|m| m.len()) else { return };
        if self.offset.is_none() {
            // The session's folder comes from its first event, which may be far back.
            let mut first = Vec::new();
            if BufReader::new(&f).read_until(b'\n', &mut first).is_ok() {
                self.apply_line(&first);
            }
        }
        let mut start = match self.offset {
            Some(o) if o <= len => o,
            // First read, or the file was replaced: its tail.
            _ => {
                *self = Log { cwd: self.cwd.take(), ..Default::default() };
                len.saturating_sub(FIRST_READ)
            }
        };
        if start == len || f.seek(SeekFrom::Start(start)).is_err() {
            self.offset = Some(start);
            return;
        }
        let mut reader = BufReader::new(f);
        if self.offset.is_none() && start > 0 {
            // Mid-line: skip to the next one.
            let mut skip = Vec::new();
            start += reader.read_until(b'\n', &mut skip).unwrap_or(0) as u64;
        }
        let mut line = std::mem::take(&mut self.partial);
        loop {
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    start += n as u64;
                    if line.ends_with(b"\n") {
                        self.apply_line(&line);
                        line.clear();
                    }
                }
            }
        }
        self.partial = line;
        self.offset = Some(start);
    }

    fn apply_line(&mut self, line: &[u8]) {
        const WANTED: [&[u8]; 4] =
            [br#"{"type":"assistant.turn_"#, br#"{"type":"permission."#, br#"{"type":"session.s"#, br#"{"type":"session.resume""#];
        // Most lines are messages and tool output; parse only the few that matter.
        if !WANTED.iter().any(|p| line.starts_with(p)) {
            return;
        }
        let Ok(e) = serde_json::from_slice::<Event>(line) else { return };
        self.apply(&e);
    }

    fn apply(&mut self, e: &Event) {
        let d = &e.data;
        match e.kind.as_str() {
            "session.start" | "session.resume" => {
                // A resumed session starts afresh: what was open before was dropped.
                (self.in_turn, self.ended) = (false, false);
                self.pending.clear();
                if let Some(cwd) = d.pointer("/context/cwd").and_then(|c| c.as_str()) {
                    self.cwd = Some(PathBuf::from(cwd));
                }
            }
            "session.shutdown" => {
                (self.in_turn, self.ended) = (false, true);
                self.pending.clear();
            }
            "assistant.turn_start" => self.in_turn = true,
            "assistant.turn_end" => self.in_turn = false,
            "permission.requested" => {
                let (Some(id), Some(at)) = (d["requestId"].as_str(), e.timestamp.as_deref().and_then(millis)) else { return };
                self.pending.insert(id.to_owned(), (at, asks(&d["promptRequest"])));
            }
            "permission.completed" => {
                if let Some(id) = d["requestId"].as_str() {
                    self.pending.remove(id);
                }
            }
            _ => {}
        }
    }

    /// What the oldest request open for [`ASKING`] asks, if any.
    fn asking(&self, now_ms: i64) -> Option<&str> {
        self.pending
            .values()
            .filter(|(at, _)| now_ms - at >= ASKING.as_millis() as i64)
            .min_by_key(|(at, _)| *at)
            .map(|(_, asks)| asks.as_str())
    }
}

fn millis(ts: &str) -> Option<i64> {
    ts.parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond())
}

/// "Shell cargo test", "Write report.md": the kind of request and what it acts on.
fn asks(p: &serde_json::Value) -> String {
    let field = |k: &str| p[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let kind = field("kind").unwrap_or("tool");
    let target = field("fullCommandText").or_else(|| field("fileName")).or_else(|| field("path")).or_else(|| field("intention"));
    let mut kind_name = kind.to_owned();
    if let Some(c) = kind_name.get_mut(..1) {
        c.make_ascii_uppercase();
    }
    let s = match target {
        Some(t) => format!("{kind_name} {}", t.lines().next().unwrap_or_default()),
        None => kind_name,
    };
    if s.chars().count() > 48 { s.chars().take(47).collect::<String>() + "…" } else { s }
}

/// The chats' titles in VS Code, by the harness's session id.
fn titles() -> anyhow::Result<HashMap<String, String>> {
    use rusqlite::{Connection, OpenFlags};
    let db = agent_host_db().ok_or_else(|| anyhow::anyhow!("no VS Code config folder"))?;
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_millis(200))?;
    let mut stmt = conn.prepare("SELECT provider_data, metadata FROM chats_v2")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)))?;
    let mut out = HashMap::new();
    for (provider, meta) in rows.flatten() {
        let json = |s: Option<String>| s.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let (Some(provider), Some(meta)) = (json(provider), json(meta)) else { continue };
        let (Some(id), Some(title)) = (provider["sdkSessionId"].as_str(), meta.pointer("/data/summary").and_then(|s| s.as_str())) else {
            continue;
        };
        if !title.trim().is_empty() {
            out.insert(id.to_owned(), title.trim().to_owned());
        }
    }
    Ok(out)
}

/// `Code/User/globalStorage/agent-host.db` in the user's config folder.
fn agent_host_db() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?
    };
    Some(base.join("Code").join("User").join("globalStorage").join("agent-host.db"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const START: &str = r#"{"type":"session.start","data":{"sessionId":"s","context":{"cwd":"/home/u/proj"}},"timestamp":"2026-12-21T10:00:00.000Z"}"#;

    fn line(kind: &str, data: &str, ts: &str) -> String {
        format!(r#"{{"type":"{kind}","data":{data},"id":"x","parentId":null,"timestamp":"{ts}"}}"#)
    }

    fn at(ts: &str) -> i64 {
        millis(ts).unwrap()
    }

    #[test]
    fn follows_turns_and_requests() {
        let dir = std::env::temp_dir().join(format!("omh-copilot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{START}").unwrap();
        writeln!(f, "{}", line("assistant.turn_start", r#"{"turnId":"1"}"#, "2026-12-21T10:00:01.000Z")).unwrap();
        writeln!(f, "{}", line("assistant.message", r#"{"content":"{\"type\":\"permission.requested\"}"}"#, "2026-12-21T10:00:01.500Z")).unwrap();
        let ask = r#"{"requestId":"r1","promptRequest":{"kind":"shell","fullCommandText":"cargo test --locked\nmore"}}"#;
        writeln!(f, "{}", line("permission.requested", ask, "2026-12-21T10:00:02.000Z")).unwrap();
        // Half a line: the rest comes later.
        write!(f, r#"{{"type":"permission.completed","data":{{"requestId":"r1","#).unwrap();
        f.flush().unwrap();

        let mut log = Log::default();
        log.update(&path);
        assert_eq!(log.cwd.as_deref(), Some(Path::new("/home/u/proj")));
        assert!(log.in_turn);
        assert_eq!(log.asking(at("2026-12-21T10:00:02.100Z")), None, "VS Code may still answer it itself");
        assert_eq!(log.asking(at("2026-12-21T10:00:03.000Z")), Some("Shell cargo test --locked"));

        writeln!(f, r#""decisionSource":"human_response"}},"timestamp":"2026-12-21T10:00:09.000Z"}}"#).unwrap();
        writeln!(f, "{}", line("assistant.turn_end", r#"{"turnId":"1"}"#, "2026-12-21T10:00:10.000Z")).unwrap();
        f.flush().unwrap();
        log.update(&path);
        assert_eq!(log.asking(at("2026-12-21T10:00:20.000Z")), None);
        assert!(!log.in_turn);

        writeln!(f, "{}", line("permission.requested", r#"{"requestId":"r2","promptRequest":{"kind":"write","fileName":"a.md"}}"#, "2026-12-21T10:00:11.000Z")).unwrap();
        writeln!(f, "{}", line("session.shutdown", "{}", "2026-12-21T10:00:12.000Z")).unwrap();
        f.flush().unwrap();
        log.update(&path);
        assert!(log.ended && log.pending.is_empty(), "a shut down session drops its open requests");

        writeln!(f, "{}", line("session.resume", r#"{"context":{"cwd":"/home/u/proj"}}"#, "2026-12-21T10:01:00.000Z")).unwrap();
        f.flush().unwrap();
        log.update(&path);
        assert!(!log.ended);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn first_read_starts_at_a_line() {
        let dir = std::env::temp_dir().join(format!("omh-copilot-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{START}").unwrap();
        let filler = line("assistant.message", &format!(r#"{{"content":"{}"}}"#, "x".repeat(1 << 16)), "2026-12-21T10:00:01.000Z");
        for _ in 0..(FIRST_READ >> 16) + 4 {
            writeln!(f, "{filler}").unwrap();
        }
        writeln!(f, "{}", line("assistant.turn_start", r#"{"turnId":"9"}"#, "2026-12-21T10:05:00.000Z")).unwrap();
        f.flush().unwrap();
        let mut log = Log::default();
        log.update(&path);
        assert!(log.in_turn);
        assert_eq!(log.cwd.as_deref(), Some(Path::new("/home/u/proj")));
        assert_eq!(log.offset, Some(std::fs::metadata(&path).unwrap().len()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn requests_read_as_what_they_do() {
        let j = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(asks(&j(r#"{"kind":"write","fileName":"/a/report.md"}"#)), "Write /a/report.md");
        assert_eq!(asks(&j(r#"{"kind":"read","path":"/etc/hosts"}"#)), "Read /etc/hosts");
        assert_eq!(asks(&j("{}")), "Tool");
        assert!(valid_id("0000demo-0000-4000-8000-000000000001"));
        assert!(!valid_id("../etc"));
    }
}
