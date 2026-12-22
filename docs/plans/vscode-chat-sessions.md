# Plan: VS Code chat sessions on the hub

Status: phase 1 running (2026-12-21); phase 2 built (2026-12-22), its companion extension
not installed yet; phase 3 planned. Branch `feat/hub-approve-permissions`.

Goal: the agent sessions in VS Code's own chat (any model: LiteLLM, Argo, Copilot) get the
same treatment as Claude Code sessions. Each session gets a key with its status. The Base
flashes when one waits for you. **Allow** and **Skip** keys answer the pending request, and a
session's key brings up its window.

## What we know (checked on this machine, VS Code 1.151)

- The sessions run in VS Code's **Copilot harness**: `producer: "copilot-agent"`,
  `permissionMode: "manual"`. The model does not choose the harness.
  ([agent harnesses](https://code.visualstudio.com/docs/agents/run/agent-harnesses))
- The harness writes each session to `~/.copilot/session-state/<session id>/`:
  - `events.jsonl`: one JSON event per line, appended live. Events used here:
    - `session.start` / `session.resume`, with `data.context.cwd`, and `session.shutdown`.
    - `assistant.turn_start` / `assistant.turn_end` (working / finished); `user.message`.
    - `permission.requested`. Its `data.requestId` and `data.promptRequest` give `kind`
      (`shell`, `read`, `write`, …), `fullCommandText`, `fileName`, `intention` and
      `toolCallId`.
    - `permission.completed`, with the same `requestId` and `decisionSource`: `host_policy`
      (approved automatically) or `human_response` (you answered).
  - `inuse.<pid>.lock`: present while a process has the session open.
  - `input-request-journal/`: one small file per answered question (`sessionId`,
    `requestId`, `toolCallId`, `kind`).
- Titles: the `sessions` table in `~/.copilot/session-store.db` (`id`, `cwd`, `summary`, …).
  Read it read-only.
- **Waiting is easy to tell apart.** In one session's log, 791 automatic approvals took at
  most 0.10 s and 72 answered by hand took at least 1.34 s (median 17 s). A request
  without `permission.completed` after ~0.5 s waits for you.
- These files are the harness's internal format, not a documented API. The service already
  reads the Claude desktop app's internal files the same way (`claude/desktop.rs`). If a VS
  Code update changes them, the sessions just stop appearing.
- Hooks: the Copilot harness has `preToolUse` and `permissionRequest` hooks that can allow or
  deny (`~/.copilot/hooks/*.json`). Both run **before** the automatic rules, for every tool
  call, and the chat's own prompt waits for them. Answering through a hook would put every
  file read on the hub. **Not used for approving.**
- Accepting a pending request: VS Code has internal commands
  `workbench.action.chat.acceptTool` (Ctrl+Enter) and `workbench.action.chat.skipTool`
  (Ctrl+Alt+Enter). They take an optional `{ sessionResource }`; without it they act on the
  last focused chat. They are not in the docs, but they are in the 1.151 bundle.

## Phases

### 1. Status keys and the waiting light (no VS Code changes, no restart)

A new source in `masterhubd` (`crates/masterhubd/src/copilot.rs`, beside `claude/desktop.rs`):

- **Sessions:** every `~/.copilot/session-state/<id>/` with a live `inuse.<pid>.lock`
  (pid alive), or with events in the last 12 hours, like remote Claude sessions.
- **State from the tail of `events.jsonl`,** read incrementally from a remembered offset; the
  files grow to tens of MB:
  - working: between `assistant.turn_start` and `assistant.turn_end`;
  - waiting: a `permission.requested` with no `permission.completed` for 0.5 s;
  - finished: after `assistant.turn_end`;
  - gone: `session.shutdown`, or the lock's process ended.
- **Name:** `summary` from `session-store.db`, else the folder name of `cwd`.
- **Reported as** `Status` sources `copilot:<id>`, so the existing keys, dial and Base light
  work unchanged (check that `get_sessions` lists sources other than `claude:`). The
  alternative is the session-sources protocol (`masterhub-sessions`, `agent_session`
  widget), which the OpenCode adapter uses. That protocol is meant for external adapters;
  pick it only if `Status` sources cannot carry these sessions.
- **Tests** on a synthetic `events.jsonl` fixture (no real session data in the repo).

### 2. Allow and Skip from the hub

- When a session waits, show the request on the dial and **Allow** and **Skip** on the
  top row, like `claude-approve`: reuse `mcp::ask`, run by the service.
- **On a press:**
  1. Bring up the VS Code window for the session: the GNOME extension raises it by the
     lock's pid and the folder name in the title.
  2. Accept or skip in that window.
  3. Confirm from `events.jsonl` that **this** `requestId` completed with
     `human_response`. If something else completed, say so on the dial.
- **How to accept, two options:**
  - **(a) Keystroke:** send Ctrl+Enter or Ctrl+Alt+Enter through the virtual keyboard. No
    install is needed, but it hits whichever chat in that window was focused last. Offer it
    only when exactly one request waits in that window.
  - **(b) Companion extension (preferred):** a tiny VS Code extension that, for
    `vscode://openmasterhub.hub/accept?session=<id>` (and `/skip`), runs `acceptTool` /
    `skipTool` with that session's `sessionResource`. It is exact, with no keystrokes.
    Installing it needs one *Developer: Reload Window*, so do it when no work is open.
    **Unknown:** how a `session-state` id maps to a `sessionResource` URI. Find out first
    (experiment B).

### 3. Bring up a session from its key

- Raise the window (as in phase 2). Opening a particular chat in it needs the companion
  extension too, which needs the same id → `sessionResource` mapping.
- Without the extension, the key raises the right window and stops there.

## Experiments

- **A. Detection, live (no setup).** While a chat waits for an approval, check that
  `events.jsonl` has `permission.requested` without `permission.completed`, and that
  answering adds `permission.completed` with `decisionSource: "human_response"`. Also
  check an "Allow for this session" click and a Skip (`result.kind` other than `approved`).
  The old log had only approvals.
- **B. Session resource (needs a window reload, later).** A throwaway extension logs the
  chat session resources VS Code knows about (from the `chat.*` command arguments or the
  session list), to map them to `session-state` ids. Decides 2(b) and 3.
- **C. Copilot-harness hooks (optional, no restart).** A logging hook in `~/.copilot/hooks/`
  for `permissionRequest` and `notification`, to see whether VS Code fires them and with
  which payload. Only needed if A falls short. Remove it afterwards; it runs on every tool
  call.

## Risks

- The internal file format and commands may change with VS Code updates; keep the parsing
  tolerant and log once when the format looks different.
- The Local harness (VS Code's older mode, removed by February 2027) writes no
  `session-state`; it is not covered.
- Approving from the hub must never approve a different request than the one shown, so the
  `requestId` check in phase 2 is required, not optional.

## Phase 2 status

- Built: the companion extension `integrations/vscode`. One socket per VS Code window. It
  runs `acceptTool` / `skipTool` with `{ sessionResource }` for each of the session's names
  (`owner_session_uri`, `chat_uri` from `chats_v2`), and does nothing in windows that do not
  show the chat. `copilot::ask_on_hub` puts the request on the dial with Allow and Skip, but
  only while the extension runs. It cancels when the session stops waiting on that request,
  and checks the log afterwards.
- Tested: the extension's socket protocol in Node with a stand-in `vscode` module (ping,
  accept, bad input, permissions, cleanup).
- Not tested yet: which of the two names VS Code's chat panels use (the unknown from
  experiment B). Install it (`integrations/vscode/README.md`), reload the windows, then answer
  a real request from the hub. If neither name matches, nothing happens, and the service
  logs "VS Code did not take the answer".

## Later

- **Slack key: built (2026-12-22).** A `focus` action (`{ focus = "Slack" }`), the GNOME
  extension's `RaiseClass`, and an "App" kind in the app's action editor. Key 11 of the
  user's config. Not tested live yet: needs the extension loaded (re-login). No fallback that
  launches the app yet; for Slack closed to the tray, `RaiseClass` finds no window.
  Hyprland, Sway and KDE could implement `raise_app` with their own raise.

## Phase 1 status

- Built: `crates/masterhubd/src/copilot.rs`, `copilot:<id>` sources in the controller
  (`follow_copilot_sessions`, `is_session`), titles from `agent-host.db` through `rusqlite`
  (bundled; a new dependency, flag it in the PR). Pressing a key raises the VS Code window
  (no chat link yet).
- Checked live: four open chats listed with their VS Code titles, statuses working/ready.
- Not yet checked live: the waiting state (orange) during a real approval; experiment A.
- Known gaps: an untitled chat without a folder is named "Claude" (the Claude default in
  `publish_sessions`), so give these sessions their own fallback name. Only `Code` is
  looked for, not `Code - Insiders`.
- `chats_v2` also holds each chat's VS Code ids (`owner_session_uri` `copilotcli:/<uuid>`,
  `chat_uri` `ahp-chat://…`) next to `provider_data.sdkSessionId`. That is the likely
  `sessionResource` for phases 2 and 3, so experiment B may only need to confirm it.

## Done so far on this branch (Claude Code)

- `masterhubd claude-approve`: a `PermissionRequest` hook with Allow / Always / Deny on the
  hub. Tested with a synthetic request; a real VS Code session still to test.
- Pressing a Claude Code session's key opens it in VS Code
  (`vscode://anthropic.claude-code/open?session=…`, after `code <folder>`).
- GNOME focus backend and Shell extension (`integrations/gnome-shell`). It loads at the next
  login; still to test.
