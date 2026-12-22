//! Brings windows to the front and lists them on GNOME, through the OpenMasterHUB GNOME Shell
//! extension (`integrations/gnome-shell`): on Wayland, GNOME lets no other program do either.
//! Without the extension, GNOME has no backend and `raise` fails as before.

use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use zbus::blocking::Connection;

const BUS_NAME: &str = "org.openmasterhub.GnomeShell";
const OBJECT_PATH: &str = "/org/openmasterhub/GnomeShell";
const INTERFACE: &str = "org.openmasterhub.GnomeShell1";

fn conn() -> Option<&'static Connection> {
    static CONN: OnceLock<Option<Connection>> = OnceLock::new();
    CONN.get_or_init(|| Connection::session().ok()).as_ref()
}

/// Whether the extension is enabled in the running GNOME Shell.
pub fn running() -> bool {
    let Some(conn) = conn() else { return false };
    conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "NameHasOwner", &(BUS_NAME,))
        .ok()
        .and_then(|reply| reply.body().deserialize::<bool>().ok())
        .unwrap_or(false)
}

fn call<R: serde::de::DeserializeOwned + zbus::zvariant::Type>(
    method: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> Result<R> {
    let conn = conn().context("no D-Bus session bus")?;
    let reply = conn
        .call_method(Some(BUS_NAME), OBJECT_PATH, Some(INTERFACE), method, body)
        .context("the OpenMasterHUB GNOME Shell extension is not enabled (integrations/gnome-shell)")?;
    Ok(reply.body().deserialize()?)
}

/// Focus the window of `pid`, or of its nearest ancestor that has one; when that process has
/// several windows, the one whose title contains `title`, else the topmost.
pub fn raise(pid: u32, title: Option<&str>) -> Result<()> {
    let title = title.unwrap_or_default().to_lowercase();
    if !call::<bool>("Raise", &(pids(pid), title.as_str()))? {
        bail!("no window found for process {pid} or its parents");
    }
    Ok(())
}

/// Focus the topmost window whose class or app id matches `pattern` (case-insensitive, `*`
/// wildcards).
pub fn raise_class(pattern: &str) -> Result<()> {
    if !call::<bool>("RaiseClass", &(pattern,))? {
        bail!("no window of {pattern}");
    }
    Ok(())
}

/// Class and title of the open windows, top first.
pub fn window_list() -> Result<Vec<(String, String)>> {
    call("Windows", &())
}

/// `pid` and up to 15 of its ancestors.
fn pids(pid: u32) -> Vec<u32> {
    let mut out = vec![pid];
    while out.len() < 16 {
        match super::parent_pid(*out.last().expect("not empty")) {
            Some(p) if p > 1 => out.push(p),
            _ => break,
        }
    }
    out
}
