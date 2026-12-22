# OpenMasterHUB for VS Code

Lets a key on the MasterHUB answer a VS Code chat session that waits for a tool approval.
This covers sessions in VS Code's own chat (its Copilot harness, with any model: Copilot,
LiteLLM, a custom endpoint). Claude Code sessions use their own hook instead
([docs/CLAUDE_CODE.md](../../docs/CLAUDE_CODE.md)).

`masterhubd` shows every chat session on the session keys without this extension. While the
extension runs, a session that waits for you also puts its request on the dial, with
**Allow** and **Skip** on the top row. VS Code's own prompt stays up, and whichever is
answered first wins.

## How it works

Each VS Code window runs a copy that listens on
`$XDG_RUNTIME_DIR/openmasterhub-vscode/<pid>.sock`. The folder is private to you (`0700`), and
so is the socket (`0600`). On a key press, `masterhubd` sends the session's names to every
window. Each window runs VS Code's `workbench.action.chat.acceptTool` (or `skipTool`) for that
session; the command does nothing in a window that does not show that chat. The service then
checks the session's log (`~/.copilot/session-state/<id>/events.jsonl`) to see that the
request was answered. If the chat is not open in any window, the log says so.

Those two commands are internal to VS Code, not part of its extension API, so a VS Code update
can change them. Linux and macOS only for now.

## Install

```sh
python3 integrations/vscode/package.py /tmp
code --install-extension /tmp/openmasterhub-vscode-0.1.0.vsix
```

Then run **Developer: Reload Window** in each open VS Code window, including the Agents
window, or restart VS Code. The extension declares support for the Agents window
(`capabilities.agentsWindow.supported`), which runs only such extensions by default; that is
where VS Code's agent sessions are answered. Check
that it runs with `ls $XDG_RUNTIME_DIR/openmasterhub-vscode/` (one socket per window).
Remove it with `code --uninstall-extension openmasterhub.openmasterhub-vscode`.
