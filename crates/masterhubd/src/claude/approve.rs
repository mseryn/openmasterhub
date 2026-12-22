//! `masterhubd claude-approve`: a Claude Code `PermissionRequest` hook that shows the request on
//! the dial and **Allow**, **Always** and **Deny** on the top row of keys, and answers Claude Code
//! with the key pressed (see `docs/CLAUDE_CODE.md`).
//!
//! Claude Code shows its own prompt as well (the terminal, the VS Code panel); whichever is
//! answered first wins. When the prompt is answered there, the session leaves `attention` and the
//! keys go back. The hook prints nothing, so Claude Code just asks as usual, when the service, the
//! keypad or the dial is missing, or when the dial is pressed.

use std::cell::Cell;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use masterhub_core::config::{Color, Config};
use masterhub_core::ipc::{Request, SessionInfo, Status, call_once};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mcp::ask::{self, Answer, Ask};

const ALLOW: &str = "Allow";
const ALWAYS: &str = "Always";
const DENY: &str = "Deny";
/// How often the session's status is checked, to notice a prompt answered in Claude Code.
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// The status hook for the same event runs alongside this one: until the session has been seen
/// waiting, give it this long before a status other than `attention` counts as answered.
const GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HookInput {
    session_id: String,
    hook_event_name: String,
    tool_name: String,
    tool_input: Option<Value>,
    /// Claude Code's own "always allow" rules for this request, as permission update entries.
    permission_suggestions: Vec<Value>,
    cwd: Option<String>,
}

pub fn hook() {
    let mut text = String::new();
    if std::io::stdin().read_to_string(&mut text).is_err() {
        return;
    }
    let Ok(input) = serde_json::from_str::<HookInput>(&text) else { return };
    if input.hook_event_name != "PermissionRequest" {
        return;
    }
    // Any failure (no service, no keypad or dial) leaves the decision to Claude Code's prompt.
    // Claude Code shows a hook's stderr only in its debug output.
    match decide(&input) {
        Ok(Some(output)) => println!("{output}"),
        Ok(None) => {}
        Err(e) => eprintln!("masterhubd claude-approve: {e:#}"),
    }
}

fn decide(input: &HookInput) -> Result<Option<Value>> {
    let source = format!("claude:{}", input.session_id);
    let (font, ring) = config_look();
    let mut q = Ask::new(question(&input.tool_name, input.tool_input.as_ref()), choices(input), font)?;
    if let Some(ring) = ring {
        q.ring = ring;
    }
    q.from = session(&source).map(|s| s.name).or_else(|| folder_name(input.cwd.as_deref()));
    q.session = Some(source.clone());

    let started = Instant::now();
    let checked = Cell::new(started);
    let seen_waiting = Cell::new(false);
    let poll = || {
        if checked.get().elapsed() < CHECK_EVERY {
            return None;
        }
        checked.set(Instant::now());
        // Unknown session (no status hook installed): only the keys can end the question.
        let status = session(&source)?.status;
        if status == Status::Attention {
            seen_waiting.set(true);
            return None;
        }
        (seen_waiting.get() || started.elapsed() >= GRACE).then_some(Answer::Cancelled)
    };
    Ok(match ask::run(&q, &poll, &|| {})? {
        Answer::Chose(label) => Some(output(&label, &input.permission_suggestions)),
        Answer::Dismissed | Answer::Unavailable | Answer::Cancelled => None,
    })
}

fn choices(input: &HookInput) -> Vec<(String, Option<Color>)> {
    let mut c = vec![(ALLOW.to_owned(), Color::parse("#2da44e"))];
    if !input.permission_suggestions.is_empty() {
        c.push((ALWAYS.to_owned(), Color::parse("#1f6feb")));
    }
    c.push((DENY.to_owned(), Color::parse("#cf222e")));
    c
}

/// The hook's answer for the key pressed.
fn output(label: &str, suggestions: &[Value]) -> Value {
    let decision = match label {
        ALLOW => json!({ "behavior": "allow" }),
        ALWAYS => json!({ "behavior": "allow", "updatedPermissions": suggestions }),
        _ => json!({ "behavior": "deny", "message": "Denied on the MasterHUB" }),
    };
    json!({ "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision } })
}

/// "Bash\ncargo test --locked": the tool, then what it would act on, in full as far as the dial
/// has room.
fn question(tool: &str, input: Option<&Value>) -> String {
    let field = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    // mcp__server__tool → tool
    let name = tool.rsplit("__").next().filter(|n| !n.is_empty()).unwrap_or("A tool");
    let target = match tool {
        "Bash" => field("command"),
        "Edit" | "MultiEdit" | "Write" | "Read" | "NotebookEdit" => field("file_path").or_else(|| field("notebook_path")),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        "Grep" | "Glob" => field("pattern"),
        _ => field("description"),
    };
    let text = match target {
        Some(t) => format!("{name}\n{t}"),
        None => name.to_owned(),
    };
    if text.chars().count() > ask::MAX_QUESTION {
        text.chars().take(ask::MAX_QUESTION - 1).collect::<String>() + "…"
    } else {
        text
    }
}

/// The config's font and `attention` colour, like the MCP `ask` tool; defaults when the service
/// cannot give them.
fn config_look() -> (Option<std::path::PathBuf>, Option<Color>) {
    let load = || -> Result<Config> {
        let text: String = serde_json::from_value(call_once(Request::GetConfig)?)?;
        let path: String = serde_json::from_value(call_once(Request::GetConfigPath)?)?;
        Config::parse_unchecked(&text, Path::new(&path).parent().unwrap_or(Path::new(".")))
    };
    match load() {
        Ok(c) => (c.font, Some(c.status.attention)),
        Err(_) => (None, None),
    }
}

fn session(source: &str) -> Option<SessionInfo> {
    let sessions: Vec<SessionInfo> = serde_json::from_value(call_once(Request::GetSessions).ok()?).ok()?;
    sessions.into_iter().find(|s| s.source == source)
}

fn folder_name(cwd: Option<&str>) -> Option<String> {
    cwd?.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_shows_the_tool_and_its_target() {
        let cmd = json!({ "command": "cargo test --locked", "description": "Run tests" });
        assert_eq!(question("Bash", Some(&cmd)), "Bash\ncargo test --locked");
        assert_eq!(question("Edit", Some(&json!({ "file_path": "/src/main.rs" }))), "Edit\n/src/main.rs");
        assert_eq!(question("mcp__github__create_issue", None), "create_issue");
        let long = json!({ "command": "x".repeat(400) });
        assert_eq!(question("Bash", Some(&long)).chars().count(), ask::MAX_QUESTION);
    }

    #[test]
    fn always_is_offered_only_with_suggestions() {
        let mut input = HookInput::default();
        let labels = |i: &HookInput| choices(i).into_iter().map(|(l, _)| l).collect::<Vec<_>>();
        assert_eq!(labels(&input), [ALLOW, DENY]);
        input.permission_suggestions = vec![json!({ "type": "addRules" })];
        assert_eq!(labels(&input), [ALLOW, ALWAYS, DENY]);
    }

    #[test]
    fn answers_carry_claude_codes_decision() {
        let rule = json!({ "type": "addRules", "rules": [{ "toolName": "Bash", "ruleContent": "ls" }], "behavior": "allow", "destination": "localSettings" });
        let decision = |label| output(label, std::slice::from_ref(&rule))["hookSpecificOutput"]["decision"].clone();
        assert_eq!(decision(ALLOW), json!({ "behavior": "allow" }));
        assert_eq!(decision(ALWAYS), json!({ "behavior": "allow", "updatedPermissions": [rule] }));
        assert_eq!(decision(DENY)["behavior"], "deny");
        assert_eq!(output(ALLOW, &[])["hookSpecificOutput"]["hookEventName"], "PermissionRequest");
    }

    #[test]
    fn folder_name_is_the_last_component() {
        assert_eq!(folder_name(Some("/home/u/openmasterhub/")).as_deref(), Some("openmasterhub"));
        assert_eq!(folder_name(None), None);
    }
}
