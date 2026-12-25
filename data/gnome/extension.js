import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const NAME = 'org.whittle.Focus';

export default class WhittleFocus extends Extension {
    enable() {
        this._signal = global.display.connect('notify::focus-window', () => this._tell());
        // It may start later than this does.
        this._watch = Gio.bus_watch_name(Gio.BusType.SESSION, NAME, Gio.BusNameWatcherFlags.NONE,
            () => { this._there = true; this._tell(); },
            () => { this._there = false; });
    }

    disable() {
        global.display.disconnect(this._signal);
        Gio.bus_unwatch_name(this._watch);
        this._signal = this._watch = null;
        this._there = false;
    }

    _tell() {
        if (!this._there)
            return;
        const pid = global.display.focus_window?.get_pid() ?? 0;
        Gio.DBus.session.call(NAME, '/org/whittle/Focus', NAME, 'InUse',
            new GLib.Variant('(s)', [pid > 0 ? `${pid}` : '']), null, Gio.DBusCallFlags.NO_AUTO_START, -1, null, null);
    }
}
