//! Keeps the program you are using smooth while others work.
//!
//! When a program you are not looking at takes a large share of the processor, its
//! control group is marked idle, so it gets what the rest leave, and it is kept off one or
//! two of the fastest cores. It is let go the moment you switch to it. Never held back: the program in use and everything it started, and
//! anything playing or recording sound.
//!
//! Marking it idle is not enough by itself. It would still fill the other half of a core
//! the program in use runs on, and take the fast cores and leave it a slow one.
//!
//! systemd does the changing, in the user's own session, and a user may place their own
//! programs, so none of this needs root.
//! What was changed is noted before the change, and systemd undoes it whenever the
//! service ends, for any reason.

use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const UNIT: &str = "whittle-focus";
const TICK: Duration = Duration::from_secs(1);

#[derive(Subcommand)]
pub enum Focus {
    /// Start watching, until `off` or logging out
    On,
    /// Stop, and let everything go
    Off,
    /// Show whether it is on and what is held back
    Status,
    /// Watch in the foreground. What `on` starts
    #[command(hide = true)]
    Watch {
        /// Watch the programs in this slice
        #[arg(long, default_value = "app.slice")]
        slice: String,
    },
    #[command(hide = true)]
    Undo,
}

pub fn run(command: Focus, notes: Option<&Path>) -> Result<()> {
    let held = || Held::load(notes);
    match command {
        Focus::On => on(),
        Focus::Off => {
            ensure!(active(), "it is not on");
            systemctl(&["stop", UNIT])?;
            say!("Off. Nothing is held back.");
            Ok(())
        }
        Focus::Status => {
            if !active() {
                say!("Off. Turn it on with `whittle focus on`.");
                return Ok(());
            }
            let held = held()?;
            say!("On. {}", if held.units.is_empty() { "Nothing is held back right now." } else { "Held back:" });
            for unit in held.units.keys() {
                say!("  {}", readable(unit));
            }
            say!("\nWhat it did: journalctl --user -u {UNIT}");
            Ok(())
        }
        Focus::Watch { slice } => watch(&slice, held()?),
        Focus::Undo => held()?.release_all(),
    }
}

fn on() -> Result<()> {
    ensure!(!active(), "it is already on");
    // Fail here, where it can be read, rather than in the service.
    let socket = socket()?;
    in_use(&socket)?;
    // Installed as a unit of its own, for every login.
    if systemctl(&["cat", UNIT]).is_ok() {
        systemctl(&["start", UNIT])?;
        say!("On.");
        return Ok(());
    }
    let me = std::env::current_exe()?;
    let me = me.to_str().context("whittle is in a folder with an unusual name")?;
    let status = Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", "--expand-environment=no"])
        .arg(format!("--unit={UNIT}"))
        .arg(format!("--setenv=NIRI_SOCKET={}", socket.display()))
        .arg(format!("--property=ExecStopPost=\"{me}\" focus undo"))
        .args(["--", me, "focus", "watch"])
        .status()
        .context("starting systemd-run")?;
    ensure!(status.success(), "could not start the service");
    say!("On until you log out. Programs you aren't using give way to the one you are.");
    say!("See what it does with `whittle focus status`, and stop it with `whittle focus off`.");
    Ok(())
}

fn active() -> bool {
    systemctl(&["is-active", "--quiet", UNIT]).is_ok()
}

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("systemctl").arg("--user").args(args).output().context("starting systemctl")?;
    ensure!(out.status.success(), "systemctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What one program did lately. Decides, and changes nothing.
#[derive(Default, Debug)]
struct Recent {
    busy: u32,
    calm: u32,
}

#[derive(Debug, PartialEq)]
enum Step {
    Hold,
    Release,
}

impl Recent {
    /// `share` is how much of the whole processor it used since the last look.
    fn step(&mut self, share: f64, in_use: bool, held: bool) -> Option<Step> {
        if in_use {
            *self = Recent::default();
            return held.then_some(Step::Release);
        }
        // Between the two it stays as it is, or it would flip back and forth.
        self.busy = if share >= 0.25 { self.busy + 1 } else { 0 };
        self.calm = if share < 0.10 { self.calm + 1 } else { 0 };
        if !held && self.busy >= 2 {
            Some(Step::Hold)
        } else if held && self.calm >= 10 {
            Some(Step::Release)
        } else {
            None
        }
    }
}

/// Units held back, with the share each had before. Kept in a file, so that whoever
/// cleans up knows.
struct Held {
    units: BTreeMap<String, String>,
    path: PathBuf,
}

impl Held {
    /// From the folder given, or the one that is emptied when you log out.
    fn load(dir: Option<&Path>) -> Result<Held> {
        let dir = match dir {
            Some(dir) => dir.to_path_buf(),
            None => std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?.into(),
        };
        let path = dir.join("whittle-focus.json");
        let units = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Held { units, path })
    }

    fn save(&self) -> Result<()> {
        if self.units.is_empty() {
            let _ = fs::remove_file(&self.path);
            return Ok(());
        }
        // Renamed into place, so it is never half written.
        let new = self.path.with_extension("new");
        fs::write(&new, serde_json::to_vec(&self.units)?)?;
        Ok(fs::rename(new, &self.path)?)
    }

    fn hold(&mut self, unit: &str) -> Result<()> {
        let before = match systemctl(&["show", "--property=CPUWeight", "--value", "--", unit])?.as_str() {
            // Someone already asked for this, so it is not ours to undo.
            "idle" => return Ok(()),
            "[not set]" => String::new(),
            weight => weight.to_string(),
        };
        self.units.insert(unit.to_string(), before);
        self.save()?;
        set_share(unit, "idle")
    }

    fn release(&mut self, unit: &str) -> Result<()> {
        let Some(before) = self.units.get(unit) else { return Ok(()) };
        if let (Some(cores), Ok(folder)) = (Cores::read(), folder_of(unit)) {
            cores.open(&folder);
        }
        // A unit that has ended took its setting with it.
        let result = set_share(unit, before);
        if result.is_err() && systemctl(&["is-active", "--quiet", "--", unit]).is_ok() {
            return result;
        }
        self.units.remove(unit);
        self.save()
    }

    fn release_all(&mut self) -> Result<()> {
        let mut outcome = Ok(());
        for unit in self.units.keys().cloned().collect::<Vec<_>>() {
            outcome = self.release(&unit).and(outcome);
        }
        outcome
    }
}

/// Which cores work held back may use.
struct Cores {
    all: libc::cpu_set_t,
    rest: libc::cpu_set_t,
}

impl Cores {
    /// None when there are too few to leave one free.
    fn read() -> Option<Cores> {
        let all = placement(0)?;
        let mut rest = all;
        let list: Vec<Cpu> = (0..libc::CPU_SETSIZE as usize)
            // SAFETY: only looks at a bit within the set.
            .filter(|cpu| unsafe { libc::CPU_ISSET(*cpu, &all) })
            .map(|id| {
                let read = |file| fs::read_to_string(format!("/sys/devices/system/cpu/cpu{id}/{file}"));
                let core = read("topology/thread_siblings_list").unwrap_or_else(|_| id.to_string());
                let speed = read("cpufreq/cpuinfo_max_freq").ok().and_then(|s| s.trim().parse().ok());
                Cpu { id, core, speed: speed.unwrap_or(0) }
            })
            .collect();
        let free = keep_free(&list);
        // SAFETY: the numbers came from a set of this size.
        free.iter().for_each(|cpu| unsafe { libc::CPU_CLR(*cpu, &mut rest) });
        (!free.is_empty()).then_some(Cores { all, rest })
    }

    fn keep_off(&self, folder: &Path) {
        move_threads(folder, &self.all, &self.rest);
    }

    fn open(&self, folder: &Path) {
        move_threads(folder, &self.rest, &self.all);
    }
}

struct Cpu {
    id: usize,
    /// The same for both halves of a core that runs two threads.
    core: String,
    speed: u64,
}

/// The fastest one or two whole cores. Two of twelve were measured to help more than one
/// does. On a small processor two would take too much from the work held back.
fn keep_free(cpus: &[Cpu]) -> Vec<usize> {
    let mut cores: Vec<(u64, &str)> = Vec::new();
    for cpu in cpus {
        if !cores.iter().any(|(_, core)| *core == cpu.core) {
            cores.push((cpu.speed, &cpu.core));
        }
    }
    if cores.len() < 2 {
        return vec![];
    }
    let count = (cores.len() / 6).clamp(1, 2);
    // A stable sort, so the first of equals comes first.
    cores.sort_by_key(|(speed, _)| std::cmp::Reverse(*speed));
    cpus.iter().filter(|cpu| cores[..count].iter().any(|(_, core)| *core == cpu.core)).map(|cpu| cpu.id).collect()
}

/// Every process in a control group and those below it.
fn members(folder: &Path) -> Vec<u32> {
    let list = fs::read_to_string(folder.join("cgroup.procs")).unwrap_or_default();
    let mut all: Vec<u32> = list.lines().filter_map(|pid| pid.parse().ok()).collect();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            all.extend(members(&entry.path()));
        }
    }
    all
}

/// Where a unit's control group is.
fn folder_of(unit: &str) -> Result<PathBuf> {
    let path = systemctl(&["show", "--property=ControlGroup", "--value", "--", unit])?;
    ensure!(path.len() > 1, "{unit} is not running");
    Ok(PathBuf::from(format!("/sys/fs/cgroup{path}")))
}

/// Where a thread may run. 0 is this one.
fn placement(thread: u32) -> Option<libc::cpu_set_t> {
    // SAFETY: the kernel fills in a set of the size given.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let failed = libc::sched_getaffinity(thread as _, size_of::<libc::cpu_set_t>(), &mut set);
        (failed == 0).then_some(set)
    }
}

/// Moves the threads that are placed exactly so. Any placed otherwise had a reason.
fn move_threads(folder: &Path, from: &libc::cpu_set_t, to: &libc::cpu_set_t) {
    // Again if there were any, since one may have started another meanwhile, which then
    // has the same place as its parent had.
    for _ in 0..5 {
        let mut moved = false;
        for pid in members(folder) {
            for thread in fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
                let Some(thread) = thread.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                    continue;
                };
                // SAFETY: only compares two sets, and reads one of the size given.
                unsafe {
                    if placement(thread).is_some_and(|now| libc::CPU_EQUAL(&now, from)) {
                        moved |= libc::sched_setaffinity(thread as _, size_of::<libc::cpu_set_t>(), to) == 0;
                    }
                }
            }
        }
        if !moved {
            break;
        }
    }
}

fn set_share(unit: &str, share: &str) -> Result<()> {
    systemctl(&["set-property", "--runtime", "--", unit, &format!("CPUWeight={share}")]).map(drop)
}

fn watch(slice: &str, mut held: Held) -> Result<()> {
    let socket = socket()?;
    let root = folder_of(slice)?;
    let cores = std::thread::available_parallelism()?.get() as f64;

    // Something left by one that could not clean up is let go first.
    held.release_all()?;

    let mut events = subscribe(&socket)?;
    let mut recent: BTreeMap<String, Recent> = BTreeMap::new();
    let places = Cores::read();
    let mut before = usage(&root);
    let mut looked = Instant::now();
    let mut window = in_use(&socket)?;
    let mut front = programs(&root, window);
    let mut sound = Sound { root: root.clone(), programs: BTreeSet::new(), asked: None };
    println!("Watching {}", root.display());
    loop {
        let wait = TICK.saturating_sub(looked.elapsed());
        if changed(&mut events, wait)? {
            let now = in_use(&socket)?;
            // Most changes are only to a title. No window at all means a menu or an empty
            // screen, and says nothing about what is wanted next.
            if now.is_none() || now == window {
                continue;
            }
            window = now;
            front = programs(&root, window);
            // At once, since it is what you are looking at now.
            for unit in held.units.keys().cloned().collect::<Vec<_>>() {
                if front.as_ref().is_none_or(|f| f.contains(&unit)) {
                    held.release(&unit)?;
                    println!("Let go: {}", readable(&unit));
                }
            }
        }
        if looked.elapsed() < TICK {
            continue;
        }
        let (now, seconds) = (usage(&root), looked.elapsed().as_secs_f64());
        looked = Instant::now();
        recent.retain(|unit, _| now.contains_key(unit));
        for unit in held.units.keys().cloned().collect::<Vec<_>>() {
            if !now.contains_key(&unit) {
                held.release(&unit)?;
            } else if sound.made_by(&unit) {
                held.release(&unit)?;
                println!("Let go: {}, which is using sound", readable(&unit));
            }
        }
        for (unit, used) in &now {
            let Some(earlier) = before.get(unit) else { continue };
            let share = used.saturating_sub(*earlier) as f64 / 1e6 / seconds / cores;
            let in_front = front.as_ref().is_none_or(|f| f.contains(unit));
            let was_held = held.units.contains_key(unit);
            match recent.entry(unit.clone()).or_default().step(share, in_front, was_held) {
                Some(Step::Release) => {
                    held.release(unit)?;
                    println!("Let go: {}", readable(unit));
                }
                Some(Step::Hold) => {
                    // Looked up again, since the program in use may have started it just now.
                    front = programs(&root, window);
                    if front.as_ref().is_none_or(|f| f.contains(unit)) || sound.made_by(unit) {
                        recent.insert(unit.clone(), Recent::default());
                        continue;
                    }
                    // It may have ended meanwhile, which is no reason to stop.
                    match held.hold(unit) {
                        Ok(()) => println!("Held back: {}, using {:.0}% of the processor", readable(unit), share * 100.0),
                        Err(e) => eprintln!("Could not hold back {}: {e:#}", readable(unit)),
                    }
                }
                None => {}
            }
        }
        // Every time, for what it has started since from outside.
        if let Some(places) = &places {
            held.units.keys().for_each(|unit| places.keep_off(&root.join(unit)));
        }
        before = now;
    }
}

/// Processor time used by each running program in the slice, in microseconds.
fn usage(root: &Path) -> BTreeMap<String, u64> {
    let mut all = BTreeMap::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let Ok(stat) = fs::read_to_string(entry.path().join("cpu.stat")) else { continue };
        let used = stat.lines().find_map(|l| l.strip_prefix("usage_usec ")?.parse().ok());
        if let (Some(used), Ok(name)) = (used, entry.file_name().into_string()) {
            all.insert(name, used);
        }
    }
    all.remove(&format!("{UNIT}.service"));
    all
}

/// Which program in the slice a process belongs to.
fn program_of(root: &Path, pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = Path::new("/sys/fs/cgroup").join(text.trim().strip_prefix("0::/")?);
    let first = path.strip_prefix(root).ok()?.components().next()?;
    first.as_os_str().to_str().map(String::from)
}

/// The programs of a process and of everything it started. A terminal's shells can be
/// programs of their own, and a build running there is what you are watching.
///
/// None when it cannot be told, and then nothing is held back.
fn programs(root: &Path, pid: Option<u32>) -> Option<BTreeSet<String>> {
    let pid = pid?;
    // Stands in for every X11 program, so any of them could be the one in use.
    if fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.starts_with("xwayland") {
        return Some(usage(root).into_keys().collect());
    }
    Some(family(pid).into_iter().filter_map(|pid| program_of(root, pid)).collect())
}

/// A process and everything it started that is still running.
fn family(pid: u32) -> BTreeSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(child) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        // The name comes in brackets and may hold anything, so count from its end.
        let parent = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse().ok());
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(child);
        }
    }
    let (mut todo, mut found) = (vec![pid], BTreeSet::new());
    while let Some(pid) = todo.pop() {
        if found.insert(pid) {
            todo.extend(children.remove(&pid).unwrap_or_default());
        }
    }
    found
}

/// Programs playing or recording sound. Holding back a call would be heard.
struct Sound {
    root: PathBuf,
    programs: BTreeSet<String>,
    asked: Option<Instant>,
}

impl Sound {
    /// Asks PipeWire, though not every second: it takes some work to answer.
    fn made_by(&mut self, unit: &str) -> bool {
        if self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(4)) {
            self.asked = Some(Instant::now());
            let out = Command::new("pw-dump").stderr(Stdio::null()).output();
            let all: Vec<Value> =
                out.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
            self.programs =
                sound_processes(&all).into_iter().filter_map(|pid| program_of(&self.root, pid)).collect();
        }
        self.programs.contains(unit)
    }
}

fn sound_processes(all: &[Value]) -> BTreeSet<u32> {
    let pid_of = |thing: &Value| {
        thing["info"]["props"]["application.process.id"].as_u64().and_then(|p| u32::try_from(p).ok())
    };
    all.iter()
        .filter(|node| {
            let class = node["info"]["props"]["media.class"].as_str().unwrap_or("");
            class.starts_with("Stream/") && class.ends_with("/Audio") && node["info"]["state"] == "running"
        })
        .filter_map(|node| {
            // Some name their process themselves, others only through their connection.
            pid_of(node).or_else(|| {
                let client = &node["info"]["props"]["client.id"];
                all.iter().find(|c| !client.is_null() && c["id"] == *client).and_then(pid_of)
            })
        })
        .collect()
}

fn socket() -> Result<PathBuf> {
    match std::env::var_os("NIRI_SOCKET") {
        Some(path) => Ok(path.into()),
        None => bail!(
            "only the niri desktop is supported so far. Others need their own way to tell which window is in use"
        ),
    }
}

fn connect(socket: &Path, request: &str) -> Result<BufReader<UnixStream>> {
    let mut stream = UnixStream::connect(socket).context("connecting to niri")?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(format!("\"{request}\"\n").as_bytes())?;
    Ok(BufReader::new(stream))
}

/// The process behind the window in use, if there is one.
fn in_use(socket: &Path) -> Result<Option<u32>> {
    let mut line = String::new();
    connect(socket, "FocusedWindow")?.read_line(&mut line).context("asking niri")?;
    let answer: Value = serde_json::from_str(&line).context("niri gave an unknown answer")?;
    ensure!(answer.get("Ok").is_some(), "niri answered {}", line.trim());
    Ok(answer["Ok"]["FocusedWindow"]["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
}

/// A connection on which niri says something whenever something changes.
fn subscribe(socket: &Path) -> Result<UnixStream> {
    let stream = connect(socket, "EventStream")?.into_inner();
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Waits for a change, or until the time is up. What changed does not matter: niri is
/// asked again, which cannot get out of step.
fn changed(events: &mut UnixStream, wait: Duration) -> Result<bool> {
    let mut poll = libc::pollfd { fd: events.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid entry, and the count says one.
    let ready = unsafe { libc::poll(&mut poll, 1, wait.as_millis() as libc::c_int + 1) };
    if ready <= 0 {
        return Ok(false);
    }
    let (mut buf, mut any) = ([0; 4096], false);
    loop {
        match events.read(&mut buf) {
            Ok(0) => bail!("niri has gone"),
            Ok(_) => any = true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(any),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("listening to niri"),
        }
    }
}

/// A unit's name without systemd's escapes, such as `\x2d` for a dash.
fn readable(unit: &str) -> String {
    let mut out = String::new();
    let mut rest = unit;
    while let Some((start, after)) = rest.split_once("\\x") {
        out += start;
        match after.get(..2).and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                out.push(byte as char);
                rest = &after[2..];
            }
            None => {
                out += "\\x";
                rest = after;
            }
        }
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(recent: &mut Recent, share: f64, times: u32, held: bool) -> Option<Step> {
        (0..times).map(|_| recent.step(share, false, held)).last().unwrap()
    }

    #[test]
    fn holds_back_steady_work_only() {
        let mut r = Recent::default();
        assert_eq!(feed(&mut r, 0.9, 1, false), None);
        assert_eq!(feed(&mut r, 0.0, 1, false), None);
        assert_eq!(feed(&mut r, 0.9, 1, false), None, "a second burst is not steady work");
        assert_eq!(feed(&mut r, 0.9, 1, false), Some(Step::Hold));
        assert_eq!(feed(&mut Recent::default(), 0.2, 100, false), None);
    }

    #[test]
    fn lets_go_when_used_or_long_calm() {
        let mut r = Recent::default();
        assert_eq!(feed(&mut r, 0.9, 50, true), None);
        assert_eq!(feed(&mut r, 0.01, 9, true), None);
        assert_eq!(feed(&mut r, 0.01, 1, true), Some(Step::Release));
        assert_eq!(Recent::default().step(0.9, true, true), Some(Step::Release));
        assert_eq!(Recent::default().step(0.9, true, false), None);
    }

    #[test]
    fn finds_who_makes_sound() {
        let all: Vec<Value> = serde_json::from_str(
            r#"[
            {"id": 7, "info": {"props": {"application.process.id": 70}}},
            {"id": 8, "info": {"props": {"application.process.id": 80}}},
            {"id": 1, "info": {"state": "running", "props": {"media.class": "Stream/Output/Audio", "client.id": 7}}},
            {"id": 2, "info": {"state": "suspended", "props": {"media.class": "Stream/Output/Audio", "client.id": 8}}},
            {"id": 3, "info": {"state": "running", "props": {"media.class": "Stream/Input/Audio", "application.process.id": 90}}},
            {"id": 4, "info": {"state": "running", "props": {"media.class": "Audio/Sink", "client.id": 8}}},
            {"id": 5, "info": null}]"#,
        )
        .unwrap();
        assert_eq!(sound_processes(&all), BTreeSet::from([70, 90]));
    }

    #[test]
    fn leaves_whole_fast_cores_free() {
        // Like an i7-1260P: four fast cores of two threads, then eight slow ones.
        let mixed: Vec<Cpu> = (0..16)
            .map(|id| match id {
                0..8 => Cpu { id, core: (id / 2).to_string(), speed: 4_700_000 },
                _ => Cpu { id, core: id.to_string(), speed: 3_400_000 },
            })
            .collect();
        assert_eq!(keep_free(&mixed), [0, 1, 2, 3]);
        assert_eq!(keep_free(&mixed[6..10]), [6, 7], "one is enough to give up on a small one");
        assert_eq!(keep_free(&mixed[..2]), [0usize; 0], "there is only one core");
    }

    #[test]
    fn unit_names_are_readable() {
        assert_eq!(readable(r"app-nm\x2dapplet@autostart.service"), "app-nm-applet@autostart.service");
        assert_eq!(readable(r"odd\xzz\x"), r"odd\xzz\x");
    }
}
