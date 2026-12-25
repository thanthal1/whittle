//! Which window is in use. There is no common way to ask, so each kind of desktop has its
//! own:
//!
//! | | Asked through |
//! |---|---|
//! | niri, sway, Hyprland | their own sockets |
//! | COSMIC, labwc, Wayfire, river and others | a Wayland protocol made for taskbars |
//! | KDE Plasma | a small script in KWin |
//! | GNOME | a small extension, which has to be installed |
//! | everything on X11 | what every window manager tells taskbars |
//!
//! Taskbars are only told a program's name, so there its processes are looked up by that.

use crate::focus::Processes;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

/// The processes behind the window in use, or none if there is no such window.
pub type Window = Vec<u32>;

/// What says where the desktop is. A service has to be told these.
pub const VARIABLES: [&str; 7] = [
    "NIRI_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE", "WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
];

/// A name, whether it can be this one, and how to connect.
type Way = (&'static str, bool, fn() -> Result<Follow>);
type Follow = Box<dyn FnOnce(&Tell) -> Result<()> + Send>;

pub struct Desktop {
    pub name: &'static str,
    follow: Follow,
}

/// Where a desktop's thread leaves its news.
struct Tell(Sender<Result<Window>>);

impl Tell {
    fn window(&self, window: Window) -> Result<()> {
        self.0.send(Ok(window)).ok().context("nobody listens any more")
    }
    fn pid(&self, pid: Option<u64>) -> Result<()> {
        self.window(pid.and_then(|p| u32::try_from(p).ok()).filter(|p| *p > 0).into_iter().collect())
    }
}

impl Desktop {
    /// Connects to the desktop this runs in.
    pub fn find() -> Result<Desktop> {
        let has = |name: &str| env::var_os(name).is_some_and(|v| !v.is_empty());
        let mut tried = Vec::new();
        // In a Wayland session, X11 only knows of the programs that still use it.
        let wayland = has("WAYLAND_DISPLAY") && wayland_client::Connection::connect_to_env().is_ok();
        let ways: [Way; 7] = [
            ("niri", has("NIRI_SOCKET"), niri),
            ("sway", has("SWAYSOCK"), sway),
            ("Hyprland", has("HYPRLAND_INSTANCE_SIGNATURE"), hyprland),
            ("Wayland", wayland, taskbar),
            ("KDE Plasma", wayland, kwin),
            ("GNOME", wayland, gnome),
            ("X11", !wayland && has("DISPLAY"), x11),
        ];
        for (name, _, connect) in ways.into_iter().filter(|(_, possible, _)| *possible) {
            match connect() {
                Ok(follow) => return Ok(Desktop { name, follow }),
                // Left over from another session, or not that desktop.
                Err(e) => tried.push(format!("\n  {name}: {e:#}")),
            }
        }
        ensure!(!tried.is_empty(), "there is no desktop here. Run this from a program in one");
        bail!("this desktop gave no way to tell which window is in use. Tried:{}", tried.concat())
    }

    /// Tells which window is in use now, and again whenever that may have changed. Ends with
    /// an error when the desktop does.
    pub fn follow(self) -> Receiver<Result<Window>> {
        let (tell, news) = channel();
        std::thread::spawn(move || {
            let tell = Tell(tell);
            let why = match (self.follow)(&tell) {
                Ok(()) => anyhow::anyhow!("{} has gone", self.name),
                Err(e) => e.context(format!("listening to {}", self.name)),
            };
            let _ = tell.0.send(Err(why));
        });
        news
    }
}

/// Gives a desktop that is still starting, as at login, a few seconds.
fn soon(ready: impl Fn() -> Result<bool>) -> Result<bool> {
    let begun = Instant::now();
    while !ready()? {
        if begun.elapsed() > Duration::from_secs(5) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

fn connect(socket: &Path) -> Result<UnixStream> {
    UnixStream::connect(socket).with_context(|| format!("connecting to {}", socket.display()))
}

fn path_in(variable: &str) -> Result<PathBuf> {
    Ok(env::var_os(variable).with_context(|| format!("{variable} is not set"))?.into())
}

// What changed never matters below: the desktop is asked again, which cannot get out of step.

fn niri() -> Result<Follow> {
    let socket = path_in("NIRI_SOCKET")?;
    let ask = move |request: &str| -> Result<BufReader<UnixStream>> {
        let mut stream = connect(&socket)?;
        stream.write_all(format!("\"{request}\"\n").as_bytes())?;
        Ok(BufReader::new(stream))
    };
    let in_use = move |ask: &dyn Fn(&str) -> Result<BufReader<UnixStream>>| -> Result<Option<u64>> {
        let (mut line, mut answer) = (String::new(), ask("FocusedWindow")?);
        answer.get_ref().set_read_timeout(Some(Duration::from_secs(5)))?;
        answer.read_line(&mut line)?;
        let answer: Value = serde_json::from_str(&line).context("it gave an unknown answer")?;
        ensure!(answer.get("Ok").is_some(), "it answered {}", line.trim());
        Ok(answer["Ok"]["FocusedWindow"]["pid"].as_u64())
    };
    in_use(&ask)?;
    Ok(Box::new(move |tell| {
        let mut events = ask("EventStream")?;
        tell.pid(in_use(&ask)?)?;
        while more(&mut events)? {
            tell.pid(in_use(&ask)?)?;
        }
        Ok(())
    }))
}

/// Waits for news, and takes all there is. False if the other side has gone.
fn more(events: &mut BufReader<UnixStream>) -> Result<bool> {
    let waiting = events.fill_buf()?.len();
    events.consume(waiting);
    Ok(waiting > 0)
}

fn sway() -> Result<Follow> {
    const SUBSCRIBE: u32 = 2;
    const GET_TREE: u32 = 4;
    let socket = path_in("SWAYSOCK")?;
    let ask = |stream: &mut UnixStream, kind: u32, text: &str| -> Result<Vec<u8>> {
        let mut message = b"i3-ipc".to_vec();
        message.extend((text.len() as u32).to_ne_bytes());
        message.extend(kind.to_ne_bytes());
        message.extend(text.as_bytes());
        stream.write_all(&message)?;
        answer(stream)
    };
    fn answer(stream: &mut UnixStream) -> Result<Vec<u8>> {
        let mut head = [0; 14];
        stream.read_exact(&mut head)?;
        ensure!(&head[..6] == b"i3-ipc", "it gave an unknown answer");
        let mut body = vec![0; u32::from_ne_bytes([head[6], head[7], head[8], head[9]]) as usize];
        stream.read_exact(&mut body)?;
        Ok(body)
    }
    let mut asking = connect(&socket)?;
    let mut events = connect(&socket)?;
    ask(&mut asking, GET_TREE, "")?;
    Ok(Box::new(move |tell| {
        ask(&mut events, SUBSCRIBE, r#"["window", "workspace"]"#)?;
        loop {
            let tree: Value = serde_json::from_slice(&ask(&mut asking, GET_TREE, "")?)?;
            tell.pid(focused(&tree))?;
            answer(&mut events)?;
        }
    }))
}

/// The process of the focused window in sway's tree of windows.
fn focused(node: &Value) -> Option<u64> {
    if node["focused"] == true {
        return node["pid"].as_u64();
    }
    let below = ["nodes", "floating_nodes"].iter().filter_map(|k| node[*k].as_array()).flatten();
    below.into_iter().find_map(focused)
}

fn hyprland() -> Result<Follow> {
    let name = path_in("HYPRLAND_INSTANCE_SIGNATURE")?;
    // The second is where it was until 2024.
    let folder = [path_in("XDG_RUNTIME_DIR")?.join("hypr"), PathBuf::from("/tmp/hypr")]
        .into_iter()
        .map(|d| d.join(&name))
        .find(|d| d.exists())
        .context("its folder is missing")?;
    let in_use = {
        let socket = folder.join(".socket.sock");
        move || -> Result<Option<u64>> {
            let (mut stream, mut text) = (connect(&socket)?, String::new());
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.write_all(b"j/activewindow")?;
            stream.read_to_string(&mut text)?;
            Ok(serde_json::from_str::<Value>(&text).context("it gave an unknown answer")?["pid"].as_u64())
        }
    };
    in_use()?;
    let mut events = BufReader::new(connect(&folder.join(".socket2.sock"))?);
    Ok(Box::new(move |tell| {
        tell.pid(in_use()?)?;
        while more(&mut events)? {
            tell.pid(in_use()?)?;
        }
        Ok(())
    }))
}

fn x11() -> Result<Follow> {
    use x11rb::connection::Connection;
    use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
    use x11rb::protocol::xproto::{AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask};
    use x11rb::protocol::Event;

    let (x, screen) = x11rb::connect(None)?;
    let root = x.setup().roots[screen].root;
    let atom = |name: &str| -> Result<u32> { Ok(x.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let (active, pid_of) = (atom("_NET_ACTIVE_WINDOW")?, atom("_NET_WM_PID")?);
    let supported = atom("_NET_SUPPORTED")?;
    let tells = || -> Result<bool> {
        let all = x.get_property(false, root, supported, AtomEnum::ATOM, 0, 4096)?.reply()?;
        let found = all.value32().into_iter().flatten().any(|a| a == active);
        Ok(found)
    };
    ensure!(soon(tells)?, "the window manager does not tell which window is active");
    let local = x.res_query_version(1, 2)?.reply().is_ok();
    x.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE))?;
    x.flush()?;

    Ok(Box::new(move |tell| loop {
        let window = x.get_property(false, root, active, AtomEnum::WINDOW, 0, 1)?.reply()?;
        let window = window.value32().and_then(|mut v| v.next()).filter(|w| *w != 0);
        let pid = window.and_then(|window| {
            // The X server knows for certain. What the window says itself may be about a
            // process in a container, or on another machine.
            let certain = || {
                let which = ClientIdSpec { client: window, mask: ClientIdMask::LOCAL_CLIENT_PID };
                let answer = x.res_query_client_ids(&[which]).ok()?.reply().ok()?;
                answer.ids.iter().find_map(|id| id.value.first().copied())
            };
            let says = || {
                let answer = x.get_property(false, window, pid_of, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?;
                let pid = answer.value32()?.next();
                pid
            };
            local.then(certain).flatten().or_else(says)
        });
        tell.pid(pid.map(u64::from))?;
        while !matches!(x.wait_for_event()?, Event::PropertyNotify(e) if e.atom == active) {}
    }))
}

/// The other side of the script in KWin and the extension in GNOME.
struct Post {
    tell: Sender<Result<Window>>,
}

#[zbus::interface(name = "org.whittle.Focus")]
impl Post {
    fn in_use(&self, pid: &str) {
        let _ = Tell(self.tell.clone()).pid(pid.parse().ok());
    }
}

/// Lets the desktop call, and returns once it has gone.
fn receive(bus: &zbus::blocking::Connection, desktop: &'static str, tell: &Tell, ready: impl FnOnce() -> Result<()>) -> Result<()> {
    let names = zbus::blocking::fdo::DBusProxy::new(bus)?;
    let gone = names.receive_name_owner_changed_with_args(&[(0, desktop)])?;
    bus.object_server().at("/org/whittle/Focus", Post { tell: tell.0.clone() })?;
    bus.request_name("org.whittle.Focus")?;
    ready()?;
    for change in gone {
        if change.args()?.new_owner().is_none() {
            break;
        }
    }
    Ok(())
}

fn session_bus(desktop: &'static str) -> Result<zbus::blocking::Connection> {
    let bus = zbus::blocking::Connection::session()?;
    let there = zbus::blocking::fdo::DBusProxy::new(&bus)?.name_has_owner(desktop.try_into()?)?;
    ensure!(there, "it is not running");
    Ok(bus)
}

fn kwin() -> Result<Follow> {
    const KWIN: &str = "org.kde.KWin";
    const SCRIPT: &str = "whittle-focus";
    let bus = session_bus(KWIN)?;
    let file = path_in("XDG_RUNTIME_DIR")?.join("whittle-focus.js");
    Ok(Box::new(move |tell| {
        let scripting = zbus::blocking::Proxy::new(&bus, KWIN, "/Scripting", "org.kde.kwin.Scripting")?;
        // One that was killed left its script behind.
        let _: bool = scripting.call("unloadScript", &(SCRIPT,))?;
        fs::write(&file, include_str!("../data/kwin.js"))?;
        receive(&bus, KWIN, tell, || {
            let _: i32 = scripting.call("loadScript", &(file.to_str().context("an unusual path")?, SCRIPT))?;
            Ok(scripting.call("start", &())?)
        })
    }))
}

const EXTENSION: &str = "focus@whittle";

fn gnome() -> Result<Follow> {
    const SHELL: &str = "org.gnome.Shell";
    let bus = session_bus(SHELL)?;
    let extensions = zbus::blocking::Proxy::new(&bus, SHELL, "/org/gnome/Shell", "org.gnome.Shell.Extensions")?;
    let runs = || -> Result<bool> {
        let info: HashMap<String, zbus::zvariant::OwnedValue> = extensions.call("GetExtensionInfo", &(EXTENSION,))?;
        Ok(info.get("state").and_then(|s| f64::try_from(s).ok()) == Some(1.0))
    };
    let ready = if extension_folder()?.exists() { soon(runs)? } else { runs()? };
    ensure!(ready, "it needs an extension. Run `whittle focus gnome`, then log out and in again");
    Ok(Box::new(move |tell| receive(&bus, SHELL, tell, || Ok(()))))
}

fn data_home() -> Result<PathBuf> {
    path_in("XDG_DATA_HOME").or_else(|_| path_in("HOME").map(|h| h.join(".local/share")))
}

fn extension_folder() -> Result<PathBuf> {
    Ok(data_home()?.join("gnome-shell/extensions").join(EXTENSION))
}

/// Puts the extension where GNOME looks for it at the next login, and turns it on.
pub fn add_to_gnome() -> Result<()> {
    let folder = extension_folder()?;
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("metadata.json"), include_str!("../data/gnome/metadata.json"))?;
    fs::write(folder.join("extension.js"), include_str!("../data/gnome/extension.js"))?;
    say!("Added {}.", folder.display());
    // GNOME itself only takes ones that it has seen, so the setting is changed instead.
    let gsettings = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("gsettings").args(args).output().context("starting gsettings")?;
        ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
        Ok(String::from_utf8(out.stdout)?.trim().to_string())
    };
    let on = gsettings(&["get", "org.gnome.shell", "enabled-extensions"])?;
    if !on.contains(EXTENSION) {
        let others = on.trim_start_matches("@as ").trim_matches(['[', ']']);
        let comma = if others.is_empty() { "" } else { ", " };
        gsettings(&["set", "org.gnome.shell", "enabled-extensions", &format!("[{others}{comma}'{EXTENSION}']")])?;
    }
    say!("Log out and in again, and then `whittle focus on` works.");
    say!("To remove it: gnome-extensions uninstall {EXTENSION}");
    Ok(())
}

/// The protocols that taskbars use. COSMIC has its own, and the others share one.
mod toplevels {
    use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::{self as cosmic, ZcosmicToplevelHandleV1};
    use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_info_v1::{self as cosmic_list, ZcosmicToplevelInfoV1};
    use std::collections::HashMap;
    use wayland_client::backend::ObjectId;
    use wayland_client::globals::GlobalListContents;
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{self as wlr, ZwlrForeignToplevelHandleV1};
    use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{self as wlr_list, ZwlrForeignToplevelManagerV1};

    /// What the program calls itself, and whether its window is in use. The same number
    /// means that in both protocols.
    #[derive(Default)]
    pub struct Windows {
        all: HashMap<ObjectId, (String, bool)>,
        pub over: bool,
    }
    const ACTIVATED: u32 = 2;

    impl Windows {
        pub fn in_use(&self) -> Option<&str> {
            self.all.values().find(|(_, active)| *active).map(|(app, _)| app.as_str())
        }
        fn named(&mut self, id: ObjectId, app: String) {
            self.all.entry(id).or_default().0 = app;
        }
        fn state(&mut self, id: ObjectId, state: &[u8]) {
            let active = state.as_chunks::<4>().0.iter().any(|s| u32::from_ne_bytes(*s) == ACTIVATED);
            self.all.entry(id).or_default().1 = active;
        }
    }

    impl Dispatch<WlRegistry, GlobalListContents> for Windows {
        fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
    }

    macro_rules! speak {
        ($list:ty, $list_mod:ident, $handle:ty, $handle_mod:ident) => {
            impl Dispatch<$list, ()> for Windows {
                fn event(me: &mut Self, _: &$list, event: $list_mod::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                    if let $list_mod::Event::Finished = event {
                        me.over = true;
                    }
                }
                event_created_child!(Windows, $list, [$list_mod::EVT_TOPLEVEL_OPCODE => ($handle, ())]);
            }
            impl Dispatch<$handle, ()> for Windows {
                fn event(me: &mut Self, handle: &$handle, event: $handle_mod::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                    match event {
                        $handle_mod::Event::AppId { app_id } => me.named(handle.id(), app_id),
                        $handle_mod::Event::State { state } => me.state(handle.id(), &state),
                        $handle_mod::Event::Closed => {
                            me.all.remove(&handle.id());
                            handle.destroy();
                        }
                        _ => {}
                    }
                }
            }
        };
    }
    speak!(ZwlrForeignToplevelManagerV1, wlr_list, ZwlrForeignToplevelHandleV1, wlr);
    speak!(ZcosmicToplevelInfoV1, cosmic_list, ZcosmicToplevelHandleV1, cosmic);
}

fn taskbar() -> Result<Follow> {
    use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1;
    use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1;

    let wayland = wayland_client::Connection::connect_to_env()?;
    let (globals, mut queue) = wayland_client::globals::registry_queue_init::<toplevels::Windows>(&wayland)?;
    let handle = queue.handle();
    let wlr = globals.bind::<ZwlrForeignToplevelManagerV1, _, _>(&handle, 1..=3, ());
    if wlr.is_err() {
        // Its later versions only add to another protocol.
        globals
            .bind::<ZcosmicToplevelInfoV1, _, _>(&handle, 1..=1, ())
            .ok()
            .context("it has no protocol for taskbars")?;
    }
    Ok(Box::new(move |tell| {
        let mut windows = toplevels::Windows::default();
        // The windows there are, and then what is known of each.
        queue.roundtrip(&mut windows)?;
        queue.roundtrip(&mut windows)?;
        let mut last = None;
        while !windows.over {
            let now = windows.in_use().map(String::from);
            if now != last {
                tell.window(now.as_deref().map(processes_of).unwrap_or_default())?;
                last = now;
            }
            queue.blocking_dispatch(&mut windows)?;
        }
        Ok(())
    }))
}

/// The processes of a program, by what its windows call themselves. All that are open count
/// as in use, since there is no telling them apart. What they started is left out.
fn processes_of(app: &str) -> Window {
    if app.is_empty() {
        return vec![];
    }
    // SAFETY: this cannot fail and touches no memory of ours.
    let me = unsafe { libc::getuid() };
    let all: HashMap<u32, u32> = Processes::now().iter().collect();
    let mine = || all.keys().copied().filter(|p| fs::metadata(format!("/proc/{p}")).is_ok_and(|m| m.uid() == me));

    let in_unit = |pid: &u32| {
        let group = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        unit_is_for(group.trim().rsplit('/').next().unwrap_or(""), app)
    };
    let names = names_of(app, command_of(app).as_deref());
    let called = |pid: &u32| {
        let base = |path: &str| path.rsplit('/').next().unwrap_or("").to_lowercase();
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
        let line = fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let known = [base(comm.trim()), base(&exe.to_string_lossy()), base(line.split('\0').next().unwrap_or(""))];
        // The kernel keeps only 15 characters of the first.
        names.iter().any(|n| known.contains(n) || (n.len() > 15 && n.is_char_boundary(15) && known[0] == n[..15]))
    };
    let mut found: BTreeSet<u32> = mine().filter(in_unit).collect();
    if found.is_empty() {
        found = mine().filter(called).collect();
    }
    let started_by_one = |pid: &u32| all.get(pid).is_some_and(|parent| found.contains(parent));
    found.iter().copied().filter(|pid| !started_by_one(pid)).collect()
}

/// Whether systemd was told that this unit is for this program, as in
/// `app-gnome-org.gnome.Maps-123.scope`.
fn unit_is_for(unit: &str, app: &str) -> bool {
    let app = app.replace('-', "\\x2d");
    unit.starts_with("app-") && ["-", "@", "."].iter().any(|end| unit.contains(&format!("-{app}{end}")))
}

/// Everything its processes might be called.
fn names_of(app: &str, command: Option<&str>) -> BTreeSet<String> {
    // Such as `org.kde.dolphin`.
    let short = app.rsplit('.').next();
    [Some(app), short, command].into_iter().flatten().map(str::to_lowercase).filter(|n| !n.is_empty()).collect()
}

/// The command in the program's entry in the menu.
fn command_of(app: &str) -> Option<String> {
    let home = data_home().ok();
    let shared = env::var_os("XDG_DATA_DIRS").filter(|d| !d.is_empty()).unwrap_or("/usr/local/share:/usr/share".into());
    let entry = home
        .into_iter()
        .chain(env::split_paths(&shared))
        .find_map(|d| fs::read_to_string(d.join("applications").join(format!("{app}.desktop"))).ok())?;
    command_in(&entry)
}

fn command_in(entry: &str) -> Option<String> {
    let line = entry.lines().find_map(|l| l.strip_prefix("Exec="))?;
    let word = line.split_whitespace().map(|w| w.trim_matches('"')).find(|w| *w != "env" && !w.contains('='))?;
    word.rsplit('/').next().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_focused_window_in_a_tree() {
        let tree: Value = serde_json::from_str(
            r#"{"focused": false, "nodes": [{"focused": false, "pid": 1, "nodes": []},
                {"focused": false, "nodes": [], "floating_nodes": [{"focused": true, "pid": 7}]}]}"#,
        )
        .unwrap();
        assert_eq!(focused(&tree), Some(7));
        assert_eq!(focused(&serde_json::json!({"focused": true, "type": "workspace"})), None);
    }

    #[test]
    fn knows_a_program_by_its_unit_or_name() {
        assert!(unit_is_for("app-gnome-org.gnome.Maps-123.scope", "org.gnome.Maps"));
        assert!(unit_is_for(r"app-nm\x2dapplet@autostart.service", "nm-applet"));
        assert!(!unit_is_for("app-gnome-org.gnome.Maps2-123.scope", "org.gnome.Maps"));
        assert!(!unit_is_for("session-3.scope", "session"));
        let names = names_of("org.kde.dolphin", command_in("[Desktop Entry]\nExec=env A=1 /usr/bin/Dolphin-x %u\n").as_deref());
        assert_eq!(names, ["org.kde.dolphin", "dolphin", "dolphin-x"].map(String::from).into());
    }
}
