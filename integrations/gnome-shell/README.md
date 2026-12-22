# OpenMasterHUB GNOME Shell extension

On GNOME (Wayland), a program you are not looking at may not bring a window to the front or
list the open windows. This extension lets `masterhubd` do both, so a session key brings up the
session's window (the terminal, or the VS Code window with a Claude Code session) wherever you
are. It owns `org.openmasterhub.GnomeShell` on the session bus with three methods:

- `Raise(au pids, s title) → b`: focus the window of the first process in `pids` that has one,
  preferring a window whose title contains `title` (lower case); switches workspace and
  unminimizes.
- `RaiseClass(s pattern) → b`: focus the topmost window whose class or app id matches
  `pattern` (case-insensitive, `*` wildcards), for the `focus` action (`{ focus = "Slack" }`).
- `Windows() → a(ss)`: class and title of the normal windows, top first.

Any program of your user can call them, as with KWin's scripting interface on KDE. Following
the focused app for per-app profiles is not part of it yet.

## Install

```sh
uuid=openmasterhub@openmasterhub.github.io
mkdir -p ~/.local/share/gnome-shell/extensions
cp -r integrations/gnome-shell/$uuid ~/.local/share/gnome-shell/extensions/
```

Log out and back in (GNOME on Wayland finds new extensions only at login), then
`gnome-extensions enable openmasterhub@openmasterhub.github.io`. Check it with:

```sh
gdbus call --session --dest org.openmasterhub.GnomeShell \
  --object-path /org/openmasterhub/GnomeShell --method org.openmasterhub.GnomeShell1.Windows
```

GNOME Shell 45 to 49.
