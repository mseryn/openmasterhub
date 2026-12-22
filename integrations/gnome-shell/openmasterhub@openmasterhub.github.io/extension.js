// Lets masterhubd bring a window to the front on GNOME, where a program the user is not
// looking at may not focus windows itself (Wayland), and list the open windows. Owns
// org.openmasterhub.GnomeShell on the session bus while enabled. See integrations/gnome-shell.

import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const BUS_NAME = 'org.openmasterhub.GnomeShell';
const OBJECT_PATH = '/org/openmasterhub/GnomeShell';
const INTERFACE = `
<node>
  <interface name="org.openmasterhub.GnomeShell1">
    <!-- Focus the window of the first of pids that has one (a process, then its parents),
         preferring the one whose title contains title (lower case; "" for any). -->
    <method name="Raise">
      <arg type="au" direction="in" name="pids"/>
      <arg type="s" direction="in" name="title"/>
      <arg type="b" direction="out" name="raised"/>
    </method>
    <!-- Focus the topmost window whose class or app id matches pattern (case-insensitive,
         * wildcards), e.g. "Slack". -->
    <method name="RaiseClass">
      <arg type="s" direction="in" name="pattern"/>
      <arg type="b" direction="out" name="raised"/>
    </method>
    <!-- Class and title of the normal windows, top first. -->
    <method name="Windows">
      <arg type="a(ss)" direction="out" name="windows"/>
    </method>
  </interface>
</node>`;

/** Normal windows, topmost first. */
function windows() {
    const all = global.get_window_actors()
        .map(actor => actor.get_meta_window())
        .filter(w => w && w.get_window_type() === Meta.WindowType.NORMAL && !w.is_skip_taskbar());
    return global.display.sort_windows_by_stacking(all).reverse();
}

class Service {
    Raise(pids, title) {
        const all = windows();
        for (const pid of pids) {
            const own = all.filter(w => w.get_pid() === pid);
            if (own.length === 0)
                continue;
            const target = (title && own.find(w => (w.get_title() ?? '').toLowerCase().includes(title))) || own[0];
            // Switches to its workspace and unminimizes it too.
            Main.activateWindow(target);
            return true;
        }
        return false;
    }

    RaiseClass(pattern) {
        const escaped = pattern.trim().toLowerCase().replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*');
        if (!escaped)
            return false;
        const re = new RegExp(`^${escaped}$`);
        const ids = w => [w.get_wm_class(), w.get_wm_class_instance(), w.get_gtk_application_id(), w.get_sandboxed_app_id()]
            .filter(Boolean).map(id => id.toLowerCase().replace(/\.desktop$/, ''));
        const target = windows().find(w => ids(w).some(id => re.test(id)));
        if (!target)
            return false;
        Main.activateWindow(target);
        return true;
    }

    Windows() {
        return windows().map(w => [w.get_wm_class() ?? '', w.get_title() ?? '']);
    }
}

export default class OpenMasterHubExtension extends Extension {
    enable() {
        this._object = Gio.DBusExportedObject.wrapJSObject(INTERFACE, new Service());
        this._object.export(Gio.DBus.session, OBJECT_PATH);
        this._name = Gio.bus_own_name(Gio.BusType.SESSION, BUS_NAME, Gio.BusNameOwnerFlags.NONE, null, null, null);
    }

    disable() {
        Gio.bus_unown_name(this._name);
        this._object.unexport();
        this._object = null;
    }
}
