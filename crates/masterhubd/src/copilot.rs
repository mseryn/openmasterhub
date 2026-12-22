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
    /// The request it waits on: its id and, in full, what it asks.
    pub request: Option<(String, String)>,
    /// How VS Code names the session (`copilotcli:/<id>`, `ahp-chat://…`), for the companion
    /// extension.
    pub resources: Vec<String>,
}

#[derive(Default)]
pub struct CopilotSessions {
    logs: HashMap<String, Log>,
    chats: HashMap<String, Chat>,
    chats_read: Option<Instant>,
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
        if !open.is_empty() && self.chats_read.is_none_or(|t| t.elapsed() >= TITLES_EVERY) {
            self.chats = chats().unwrap_or_else(|e| {
                log::debug!("VS Code chats: {e:#}");
                std::mem::take(&mut self.chats)
            });
            self.chats_read = Some(Instant::now());
        }
        open.into_iter()
            .map(|(id, pid)| {
                let log = &self.logs[&id];
                let asking = log.asking(now_ms);
                let chat = self.chats.get(&id);
                let status = if asking.is_some() {
                    Status::Attention
                } else if log.in_turn {
                    Status::Working
                } else {
                    Status::Ready
                };
                let file = SessionFile {
                    pid: Some(pid),
                    name: chat.and_then(|c| c.title.clone()),
                    cwd: log.cwd.clone(),
                    entrypoint: Some(ENTRYPOINT.into()),
                    session_id: Some(id.clone()),
                    ..Default::default()
                };
                CopilotSession {
                    source: format!("copilot:{id}"),
                    status,
                    pid,
                    file,
                    asks: asking.map(|(_, p)| p.short.clone()),
                    request: asking.map(|(rid, p)| (rid.to_owned(), p.full.clone())),
                    resources: chat.map(|c| c.resources.clone()).unwrap_or_default(),
                }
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
    /// Open permission requests, by id.
    pending: HashMap<String, Pending>,
    cwd: Option<PathBuf>,
    /// Shut down without being resumed.
    ended: bool,
}

#[derive(Debug)]
struct Pending {
    /// When, in ms since the epoch.
    at: i64,
    /// "Shell cargo test", for a key.
    short: String,
    /// The whole command or path, for the dial.
    full: String,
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
                let p = &d["promptRequest"];
                self.pending.insert(id.to_owned(), Pending { at, short: asks(p), full: question(p) });
            }
            "permission.completed" => {
                if let Some(id) = d["requestId"].as_str() {
                    self.pending.remove(id);
                }
            }
            _ => {}
        }
    }

    /// The oldest request open for [`ASKING`], if any.
    fn asking(&self, now_ms: i64) -> Option<(&str, &Pending)> {
        self.pending
            .iter()
            .filter(|(_, p)| now_ms - p.at >= ASKING.as_millis() as i64)
            .min_by_key(|(_, p)| p.at)
            .map(|(id, p)| (id.as_str(), p))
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

/// The whole request, as far as the dial has room: "Shell\ncargo test --locked".
fn question(p: &serde_json::Value) -> String {
    let field = |k: &str| p[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut kind = field("kind").unwrap_or("tool").to_owned();
    if let Some(c) = kind.get_mut(..1) {
        c.make_ascii_uppercase();
    }
    let target = field("fullCommandText").or_else(|| field("fileName")).or_else(|| field("path")).or_else(|| field("intention"));
    let text = match target {
        Some(t) => format!("{kind}\n{t}"),
        None => kind,
    };
    let max = crate::mcp::ask::MAX_QUESTION;
    if text.chars().count() > max { text.chars().take(max - 1).collect::<String>() + "…" } else { text }
}

/// What VS Code knows about a chat.
#[derive(Debug, Default, Clone, PartialEq)]
struct Chat {
    title: Option<String>,
    resources: Vec<String>,
}

/// VS Code's chats, by the harness's session id: title and the URIs that name the session.
fn chats() -> anyhow::Result<HashMap<String, Chat>> {
    use rusqlite::{Connection, OpenFlags};
    let db = agent_host_db().ok_or_else(|| anyhow::anyhow!("no VS Code config folder"))?;
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_millis(200))?;
    let mut stmt = conn.prepare("SELECT provider_data, metadata, owner_session_uri, chat_uri FROM chats_v2")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))
    })?;
    let mut out = HashMap::new();
    for (provider, meta, owner, chat) in rows.flatten() {
        let json = |s: Option<String>| s.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let Some(provider) = json(provider) else { continue };
        let Some(id) = provider["sdkSessionId"].as_str() else { continue };
        let title = json(meta)
            .and_then(|m| m.pointer("/data/summary").and_then(|s| s.as_str()).map(str::trim).map(str::to_owned))
            .filter(|t| !t.is_empty());
        let resources = [owner, chat].into_iter().flatten().filter(|r| r.contains(':')).collect();
        out.insert(id.to_owned(), Chat { title, resources });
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

// ───────────────────── Answering from the hub (integrations/vscode) ─────────────────────

/// The companion extension's sockets, one per VS Code window.
#[cfg(unix)]
fn companion_sockets() -> Vec<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let Ok(entries) = std::fs::read_dir(base.join("openmasterhub-vscode")) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.path())
        // `<pid>.sock`; a window that crashed leaves its socket behind.
        .filter(|p| {
            p.extension().is_some_and(|x| x == "sock")
                && p.file_stem().and_then(|s| s.to_str()?.parse().ok()).is_some_and(crate::controller::process_alive)
        })
        .collect()
}

#[cfg(not(unix))]
fn companion_sockets() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(unix)]
fn send(path: &Path, msg: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.set_write_timeout(Some(Duration::from_secs(1)))?;
    writeln!(s, "{msg}")?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

#[cfg(not(unix))]
fn send(_path: &Path, _msg: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    anyhow::bail!("not supported on this platform yet")
}

/// Whether the companion extension runs in a VS Code window, so the hub can answer requests.
pub fn companion() -> bool {
    !companion_sockets().is_empty()
}

/// Ask every VS Code window to accept (or skip) the pending request of the session named by
/// `resources`; only a window that shows that chat acts. How many windows took the message.
fn answer(resources: &[String], accept: bool) -> usize {
    let msg = serde_json::json!({ "action": if accept { "accept" } else { "skip" }, "resources": resources });
    companion_sockets()
        .iter()
        .filter(|path| match send(path, &msg) {
            Ok(reply) if reply["ok"] == true => true,
            Ok(reply) => {
                log::warn!("VS Code companion {}: {}", path.display(), reply["error"]);
                false
            }
            Err(e) => {
                log::debug!("VS Code companion {}: {e:#}", path.display());
                false
            }
        })
        .count()
}

/// A session's request to put on the hub.
pub struct Question {
    pub source: String,
    pub name: Option<String>,
    /// "Shell cargo test", as the session's `doing` shows it while it waits on this request.
    pub short: String,
    /// The whole request, for the dial.
    pub full: String,
    pub resources: Vec<String>,
    pub font: Option<PathBuf>,
    pub ring: masterhub_core::config::Color,
}

/// Show the request on the dial and **Allow** and **Skip** on the top row until it is answered
/// on a key or in VS Code (the session stops waiting on it), on a thread of its own.
pub fn ask_on_hub(q: Question) {
    let spawned = std::thread::Builder::new().name("copilot-ask".into()).spawn(move || {
        use crate::mcp::ask::{self, Answer, Ask};
        use masterhub_core::config::Color;
        let choices = vec![("Allow".to_owned(), Color::parse("#2da44e")), ("Skip".to_owned(), Color::parse("#cf222e"))];
        let Ok(mut ask) = Ask::new(q.full.clone(), choices, q.font.clone()) else { return };
        (ask.ring, ask.from, ask.session) = (q.ring, q.name.clone(), Some(q.source.clone()));
        let checked = std::cell::Cell::new(Instant::now());
        let poll = || {
            if checked.get().elapsed() < Duration::from_secs(1) {
                return None;
            }
            checked.set(Instant::now());
            (!still_waiting(&q.source, &q.short)).then_some(Answer::Cancelled)
        };
        let accept = match ask::run(&ask, &poll, &|| {}) {
            Ok(Answer::Chose(label)) => label == "Allow",
            Ok(_) => return,
            Err(e) => return log::warn!("asking on the hub for {}: {e:#}", q.source),
        };
        let windows = answer(&q.resources, accept);
        log::info!("{} {}: sent to {windows} VS Code window(s)", if accept { "allowed" } else { "skipped" }, q.source);
        // The session's log says whether it took: the request is gone within a moment.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(300));
            if !still_waiting(&q.source, &q.short) {
                return;
            }
        }
        log::warn!("{}: VS Code did not take the answer; is the chat open in a VS Code window?", q.source);
    });
    if let Err(e) = spawned {
        log::error!("starting a hub question: {e}");
    }
}

/// Whether the session still waits on the request that shows as `short`.
fn still_waiting(source: &str, short: &str) -> bool {
    use masterhub_core::ipc::{Request, SessionInfo, call_once};
    let Ok(v) = call_once(Request::GetSessions) else { return false };
    let Ok(sessions) = serde_json::from_value::<Vec<SessionInfo>>(v) else { return false };
    sessions.iter().any(|s| s.source == source && s.status == Status::Attention && s.detail.doing.as_deref() == Some(short))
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
        assert!(log.asking(at("2026-12-21T10:00:02.100Z")).is_none(), "VS Code may still answer it itself");
        let (id, p) = log.asking(at("2026-12-21T10:00:03.000Z")).unwrap();
        assert_eq!((id, p.short.as_str(), p.full.as_str()), ("r1", "Shell cargo test --locked", "Shell\ncargo test --locked\nmore"));

        writeln!(f, r#""decisionSource":"human_response"}},"timestamp":"2026-12-21T10:00:09.000Z"}}"#).unwrap();
        writeln!(f, "{}", line("assistant.turn_end", r#"{"turnId":"1"}"#, "2026-12-21T10:00:10.000Z")).unwrap();
        f.flush().unwrap();
        log.update(&path);
        assert!(log.asking(at("2026-12-21T10:00:20.000Z")).is_none());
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
