//! Keeps the program you are using smooth while others work.
//!
//! For the processor, three things together, which each do little alone:
//!
//! - It gets a hundred times the usual share of the processor, from the moment you turn to
//!   it. KDE's foreground booster does the same.
//! - While others keep the processor busy and cores are slow, nothing else runs on the other
//!   half of its core. The kernel calls this core scheduling. The other half is free again
//!   whenever the program rests, so it costs the others next to nothing.
//! - Meanwhile it stays on the fast cores, unless it could use more than those.
//!
//! For the disk, others that read or write a lot wait their turn while it is busy. For the
//! memory, what the program in use holds stays, and others are swapped out instead. That
//! last one only works where root has once allowed it: see `systemd/focus-memory-*.conf`.
//!
//! Programs playing or recording sound go first too, or a busy program in front could make a
//! call stutter.
//!
//! Another processor scheduler may be loaded into the kernel (sched_ext). Those have ideas of
//! their own, and the three things above made most of them worse, so then less is done:
//! see `Scheduler`.
//!
//! systemd sets the share, in the user's own session, and a user may mark and place their
//! own programs, so none of this needs root. What was changed is noted before the change,
//! and undone whenever watching ends, for any reason.
//!
//! All but the disk goes by systemd unit. Some desktops start every program in one, and then
//! the program in use gets one of its own, as GNOME and KDE do for all. That is the one thing
//! that stays until the program ends, and it changes nothing by itself. Without a share of its
//! own, keeping others off its core makes a program slower, so without systemd only the disk
//! part is left.

use crate::cores::{self, place, placement};
use crate::bench::workload::frame_now;
use crate::desktop::{self, Desktop, Window};
use crate::idle;
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const UNIT: &str = "whittle-focus";
/// Where the kernel tells of schedulers that were loaded into it.
const SCHEDULERS: &str = "/sys/kernel/sched_ext";
/// How often to see how busy the processor is, which is one small file.
const TICK: Duration = Duration::from_millis(250);
/// How often to go through every process, once others are known to be busy.
const LOOK: Duration = Duration::from_secs(1);
/// The usual share is 100, and this is the most there is.
const SHARE: &str = "10000";
/// Others that read or write more than this between two looks wait their turn.
const HEAVY: u64 = 1 << 20;
/// Last in line for the disk. The kernel ignores the 5, and `ionice` always says 7, so it
/// tells which programs were put there by this. They pass it on to what they start.
const WAITS: libc::c_int = 3 << 13 | 5;

#[derive(Subcommand)]
pub enum Focus {
    /// Start watching, until `off` or logging out
    On,
    /// Stop, and put everything back
    Off,
    /// Show whether it is on and what it is doing
    Status,
    /// Add the extension that GNOME needs for this
    Gnome,
    /// Print which program is in use, whenever that changes
    #[command(hide = true)]
    Who,
    /// Watch, and undo everything once that ends. For systems without systemd
    #[command(hide = true)]
    Keep,
    /// Watch in the foreground. What `on` starts
    #[command(hide = true)]
    Watch {
        /// Watch the programs in this slice
        #[arg(long, default_value = "app.slice")]
        slice: String,
        /// Put memory away after this many seconds, instead of what the config says
        #[arg(long, hide = true)]
        put_away_after: Option<u64>,
        /// When to give a core to itself, instead of what the config says
        #[arg(long, hide = true)]
        own_core: Option<OwnCore>,
    },
    #[command(hide = true)]
    Undo,
}

/// `put_away_after` is what the config says, in minutes.
pub fn run(command: Focus, notes: Option<&Path>, history: &Path, put_away_after: u64, own_core: OwnCore) -> Result<()> {
    let own = runtime_dir(history);
    let given = notes;
    let notes = notes.unwrap_or(&own);
    let changes = || Changes::load(notes);
    match command {
        Focus::On => on(notes, given),
        Focus::Off => {
            ensure!(active(notes), "it is not on");
            match watcher(notes) {
                Some(pid) => end(pid, notes)?,
                None => drop(systemctl(&["stop", UNIT])?),
            }
            say!("Off. Everything is as it was.");
            Ok(())
        }
        Focus::Status => {
            if !active(notes) {
                say!("Off. Turn it on with `whittle focus on`.");
                return Ok(());
            }
            status(&changes()?, watcher(notes).is_none());
            Ok(())
        }
        Focus::Gnome => desktop::add_to_gnome(),
        Focus::Who => {
            let desktop = Desktop::find()?;
            say!("Asking {}", desktop.name);
            for window in desktop.follow() {
                let names: Vec<String> = window?.iter().map(|pid| format!("{} ({pid})", name_of(*pid))).collect();
                say!("{}", if names.is_empty() { "nothing".into() } else { names.join(", ") });
            }
            Ok(())
        }
        Focus::Keep => keep(notes, given),
        Focus::Watch { slice, put_away_after: seconds, own_core: when } => {
            let put_away_after = Duration::from_secs(seconds.unwrap_or(put_away_after * 60));
            watch(&slice, changes()?, history, put_away_after, when.unwrap_or(own_core))
        }
        Focus::Undo => changes()?.undo(),
    }
}

/// When the program in use gets a core to itself, and stays on the fast ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum OwnCore {
    /// While cores are too slow for the share alone to be enough.
    #[default]
    Auto,
    Always,
    Never,
}

/// Whether cores are too slow to share one, going by how long a frame would take on a fast one
/// beside what runs now. That is timed with a small part of one, so it says less than a whole
/// frame takes, but tells machines apart: 3 to 6 ms where the share alone left nothing late, and
/// 13 to 22 where nearly everything was. Taking a slow one for fast is the worse mistake.
#[derive(Debug, Clone, Copy)]
struct Speed {
    when: OwnCore,
    slow: Option<bool>,
}

const TOO_SLOW: f64 = 8e-3;

impl Speed {
    fn look(&mut self, cores: &Cores) {
        let slow = match self.when {
            OwnCore::Always => true,
            OwnCore::Never => false,
            OwnCore::Auto => {
                // The slow cores say nothing about the fast ones.
                let before = placement(0).filter(|_| cores.differ && place(0, &cores.fast).is_ok());
                let frame = frame_now();
                before.map(|before| place(0, &before));
                let slow = self.judge(frame);
                if self.slow != Some(slow) {
                    println!("Cores are {} now ({:.0} ms), so {}",
                        if slow { "slow" } else { "fast" }, frame * 1e3,
                        if slow { "nothing shares a core with it" } else { "the share is enough" });
                }
                slow
            }
        };
        self.slow = Some(slow);
    }

    /// It has to be clearly otherwise to change, or it could go back and forth.
    fn judge(&self, frame: f64) -> bool {
        match self.slow {
            Some(true) => frame > TOO_SLOW * 0.85,
            _ => frame > TOO_SLOW,
        }
    }
}

/// What decides who runs, and so what helps. Measured with tests/vm/schedulers.sh.
#[derive(Debug, Clone, Default, PartialEq)]
enum Scheduler {
    #[default]
    Kernel,
    /// scx_flash. The share helped in a virtual machine, and a core to itself made it worse.
    TakesShares(String),
    /// With scx_lavd both made far more frames late. With bpfland, cosmos and rusty the share
    /// did nothing. Others were not tried.
    Other(String),
}

impl Scheduler {
    fn read(folder: &Path) -> Scheduler {
        let read = |file: &str| fs::read_to_string(folder.join(file)).unwrap_or_default().trim().to_string();
        if read("state") != "enabled" {
            return Scheduler::Kernel;
        }
        // Such as flash_1.1.5_x86_64_unknown_linux_gnu.
        let name = read("root/ops").split('_').next().unwrap_or_default().to_string();
        match name.as_str() {
            "flash" => Scheduler::TakesShares(name),
            _ => Scheduler::Other(name),
        }
    }

    fn describe(&self) -> String {
        match self {
            Scheduler::Kernel => "The kernel's own processor scheduler is in charge".into(),
            Scheduler::TakesShares(name) => format!("The scheduler {name} is loaded, so only the share is set"),
            Scheduler::Other(name) => format!("The scheduler {name} is loaded, so the processor is left to it"),
        }
    }
}

fn status(changes: &Changes, by_systemd: bool) {
    let scheduler = Scheduler::read(Path::new(SCHEDULERS));
    match changes.using.as_slice() {
        [] => say!("On. No program is in use right now."),
        names => say!("On. In use: {}", names.join(", ")),
    }
    if changes.mark.is_some() || !changes.placed.is_empty() {
        say!("\nOthers are busy, so it keeps to fast cores and shares them with nobody.");
    }
    if changes.disk {
        say!("\nThe disk is busy, so others that use it a lot wait their turn.");
    }
    if scheduler != Scheduler::Kernel {
        say!("\n{}.", scheduler.describe());
    }
    if !changes.using.is_empty() && changes.shares.is_empty() && !matches!(scheduler, Scheduler::Other(_)) {
        say!("\nWithout systemd it only goes first for the disk.");
    } else if !changes.using.is_empty() && changes.memory.is_empty() {
        say!("\nIts memory is not protected, which needs root once. See the README.");
    }
    if by_systemd {
        say!("\nWhat it did: journalctl --user -u {UNIT}");
    }
}

/// Where notes are kept: a folder that is emptied when you log out, if there is one.
fn runtime_dir(state: &Path) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or(state.to_path_buf())
}

/// Whether systemd runs this user's session.
fn has_systemd() -> bool {
    Path::new("/run/systemd/system").exists() && systemctl(&["show", "--property=Version"]).is_ok()
}

fn on(notes: &Path, given: Option<&Path>) -> Result<()> {
    ensure!(!active(notes), "it is already on");
    // Fail here, where it can be read, rather than in the background.
    let desktop = Desktop::find()?.name;
    if !has_systemd() {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(state_option(given)).args(["focus", "keep"]);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // SAFETY: setsid only cuts it loose from the terminal, and may be called here.
        unsafe { command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
        command.spawn().context("starting it in the background")?;
        let begun = Instant::now();
        while !active(notes) {
            ensure!(begun.elapsed() < Duration::from_secs(5), "it did not start. Try `whittle focus watch` to see why");
            std::thread::sleep(Duration::from_millis(50));
        }
        say!("On, asking {desktop} which window is in use.");
        return Ok(());
    }
    let known = || desktop::VARIABLES.iter().filter(|v| std::env::var_os(v).is_some());
    // Installed as a unit of its own, for every login.
    if systemctl(&["cat", UNIT]).is_ok() {
        let names: Vec<&str> = known().copied().collect();
        systemctl(&[&["import-environment"], names.as_slice()].concat())?;
        systemctl(&["start", UNIT])?;
        say!("On, asking {desktop} which window is in use.");
        return Ok(());
    }
    let me = std::env::current_exe()?;
    let me = me.to_str().context("whittle is in a folder with an unusual name")?;
    let status = Command::new("systemd-run")
        .args(["--user", "--quiet", "--collect", "--expand-environment=no"])
        .arg(format!("--unit={UNIT}"))
        // Without a value it takes the one from here.
        .args(known().map(|name| format!("--setenv={name}")))
        .arg(format!("--property=ExecStopPost=\"{me}\" focus undo"))
        .args(["--", me, "focus", "watch"])
        .status()
        .context("starting systemd-run")?;
    ensure!(status.success(), "could not start the service");
    say!("On until you log out, asking {desktop} which window is in use.");
    say!("See what it does with `whittle focus status`, and stop it with `whittle focus off`.");
    Ok(())
}

fn active(notes: &Path) -> bool {
    watcher(notes).is_some() || systemctl(&["is-active", "--quiet", UNIT]).is_ok()
}

/// Watches in a process of its own, and cleans up after it however it ends.
fn keep(notes: &Path, given: Option<&Path>) -> Result<()> {
    let me = std::env::current_exe()?;
    let start = |what: &str| Command::new(&me).args(state_option(given)).args(["focus", what]).spawn();
    let mut watching = start("watch")?;
    let file = notes.join(WATCHER);
    fs::write(&file, watching.id().to_string())?;
    watching.wait()?;
    let undone = start("undo")?.wait()?;
    let _ = fs::remove_file(file);
    ensure!(undone.success(), "could not put everything back");
    Ok(())
}

/// Hands on the folder that was asked for.
fn state_option(given: Option<&Path>) -> Vec<&std::ffi::OsStr> {
    given.map_or(vec![], |dir| vec!["--state".as_ref(), dir.as_os_str()])
}

const WATCHER: &str = "whittle-focus.pid";

/// The process that watches, if `keep` started one.
fn watcher(notes: &Path) -> Option<u32> {
    let pid = fs::read_to_string(notes.join(WATCHER)).ok()?.parse().ok()?;
    // The number may since have gone to another.
    let line = fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()?;
    line.ends_with("focus\0watch\0").then_some(pid)
}

fn end(pid: u32, notes: &Path) -> Result<()> {
    // SAFETY: takes only numbers.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let begun = Instant::now();
    while notes.join(WATCHER).exists() {
        ensure!(begun.elapsed() < Duration::from_secs(10), "it did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

pub fn name_of(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string()
}

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("systemctl").arg("--user").args(args).output().context("starting systemctl")?;
    ensure!(out.status.success(), "systemctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Whether something has been busy lately. Decides, and changes nothing.
#[derive(Default, Debug)]
struct Busy {
    now: bool,
    calm: u32,
}

impl Busy {
    /// `share` is how much of the whole processor it used since the last look.
    fn step(&mut self, share: f64) -> bool {
        // Between the two it stays as it is, or it would flip back and forth.
        self.calm = if share < 0.10 { self.calm + 1 } else { 0 };
        self.now = share >= 0.25 || (self.now && self.calm < 10);
        self.now
    }
}

/// Everything that has to be put back. Kept in a file, so that whoever cleans up knows.
#[derive(Default, Serialize, Deserialize)]
struct Changes {
    /// What the program in use is called, only to show it.
    #[serde(default)]
    using: Vec<String>,
    /// Units that go first, with the share each had before.
    shares: BTreeMap<String, String>,
    /// What the kernel calls the mark on programs that share a core with no others.
    mark: Option<u64>,
    /// The processors that the program in use is kept on, if it is.
    placed: Vec<usize>,
    /// Units whose memory is protected, with how much of it was before.
    #[serde(default)]
    memory: BTreeMap<String, String>,
    /// Some programs wait their turn for the disk.
    #[serde(default)]
    disk: bool,
    #[serde(skip)]
    path: PathBuf,
    /// The control group that all of these units are in.
    #[serde(skip)]
    slice: PathBuf,
    /// How much memory to protect, in bytes.
    #[serde(skip)]
    protect: u64,
    #[serde(skip)]
    scheduler: Scheduler,
    /// The share is enough, so the program in use may share its core.
    #[serde(skip)]
    shares_core: bool,
    /// Those that were marked and placed already. What they start is so from the beginning.
    #[serde(skip)]
    marked_already: BTreeSet<u32>,
    #[serde(skip)]
    placed_already: BTreeSet<u32>,
}

impl Changes {
    fn load(dir: &Path) -> Result<Changes> {
        let path = dir.join("whittle-focus.json");
        let changes = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Changes::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Changes { path, ..changes })
    }

    fn save(&self) -> Result<()> {
        let nothing = self.shares.is_empty() && self.mark.is_none() && self.placed.is_empty();
        if nothing && self.memory.is_empty() && !self.disk && self.using.is_empty() {
            let _ = fs::remove_file(&self.path);
            return Ok(());
        }
        // Renamed into place, so it is never half written.
        let new = self.path.with_extension("new");
        fs::write(&new, serde_json::to_vec(self)?)?;
        Ok(fs::rename(new, &self.path)?)
    }

    /// These units go first, and no others.
    fn favour(&mut self, wanted: &BTreeSet<String>) -> Result<()> {
        for unit in wanted {
            if let Err(e) = self.protect(unit, &self.slice.join(unit)) {
                eprintln!("Could not protect the memory of {}: {e:#}", readable(unit));
            }
        }
        for unit in wanted {
            if self.shares.contains_key(unit) || matches!(self.scheduler, Scheduler::Other(_)) {
                continue;
            }
            let before = match systemctl(&["show", "--property=CPUWeight", "--value", "--", unit])?.as_str() {
                "[not set]" => String::new(),
                share => share.to_string(),
            };
            self.shares.insert(unit.clone(), before);
            self.save()?;
            // It may have ended meanwhile, which is no reason to stop.
            if let Err(e) = set(unit, "CPUWeight", SHARE) {
                eprintln!("Could not put {} first: {e:#}", readable(unit));
                self.shares.remove(unit);
                self.save()?;
            }
        }
        let mut outcome = Ok(());
        let mut changed: BTreeSet<String> = self.shares.keys().chain(self.memory.keys()).cloned().collect();
        changed.retain(|unit| !wanted.contains(unit) && !self.slice.ends_with(unit));
        for unit in changed {
            // A unit that has ended took its share with it.
            let share = self.shares.get(&unit).map_or(Ok(()), |share| set(&unit, "CPUWeight", share));
            let result = share.and(self.unprotect(&unit));
            if result.is_err() && systemctl(&["is-active", "--quiet", "--", &unit]).is_ok() {
                outcome = outcome.and(result);
                continue;
            }
            self.shares.remove(&unit);
            self.memory.remove(&unit);
            self.save()?;
        }
        outcome
    }

    /// Has the kernel take memory from others before it takes this unit's.
    fn protect(&mut self, unit: &str, folder: &Path) -> Result<()> {
        if self.protect == 0 || self.memory.contains_key(unit) {
            return Ok(());
        }
        let (file, much) = (folder.join("memory.min"), self.protect.to_string());
        let before = fs::read_to_string(&file)?.trim().replace("max", "infinity");
        self.memory.insert(unit.to_string(), before);
        self.save()?;
        // At once, since what is swapped out meanwhile stays out until it is needed. Starting
        // systemctl can take most of a second when memory is short.
        fs::write(&file, &much)?;
        // systemd has to know as well, or it would put its own value back some time.
        set(unit, "MemoryMin", &much)
    }

    fn unprotect(&mut self, unit: &str) -> Result<()> {
        if let Some(before) = self.memory.get(unit) {
            set(unit, "MemoryMin", before)?;
            self.memory.remove(unit);
            self.save()?;
        }
        Ok(())
    }

    /// These wait their turn for the disk, unless they have a place in line of their own.
    fn wait_for_disk(&mut self, pids: &[u32]) -> Result<()> {
        if !pids.is_empty() && !self.disk {
            self.disk = true;
            self.save()?;
        }
        pids.iter().for_each(|pid| each_thread(*pid, |thread| in_line(thread) == Some(0) && line_up(thread, WAITS)));
        Ok(())
    }

    /// These no longer wait.
    fn stop_waiting(&self, pids: impl IntoIterator<Item = u32>) {
        if self.disk {
            pids.into_iter()
                .for_each(|pid| each_thread(pid, |thread| in_line(thread) == Some(WAITS) && line_up(thread, 0)));
        }
    }

    fn nobody_waits(&mut self) -> Result<()> {
        if self.disk {
            self.stop_waiting(Processes::now().pids());
            self.disk = false;
            self.save()?;
        }
        Ok(())
    }

    /// Marks these, so that no unmarked program runs beside them on the same core.
    fn keep_apart(&mut self, pids: &BTreeSet<u32>) -> Result<()> {
        let new: Vec<u32> =
            pids.difference(&self.marked_already).copied().filter(|pid| mark_of(*pid) == Some(0)).collect();
        self.marked_already.clone_from(pids);
        if new.is_empty() {
            return Ok(());
        }
        let known = self.mark.and_then(|mark| pids.iter().copied().find(|pid| mark_of(*pid) == Some(mark)));
        // A mark is handed on from the thread that has it, so a thread is made to have it.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    match known {
                        Some(pid) => core_sched(libc::PR_SCHED_CORE_SHARE_FROM, pid, 0)?,
                        None => {
                            core_sched(libc::PR_SCHED_CORE_CREATE, 0, 0)?;
                            self.mark = mark_of(0);
                            self.save()?;
                        }
                    }
                    for pid in new {
                        // It may have ended, or belong to someone else.
                        let _ = core_sched(libc::PR_SCHED_CORE_SHARE_TO, pid, WHOLE_PROCESS);
                    }
                    Ok(())
                })
                .join()
                .expect("marking does not panic")
        })
    }

    /// Keeps these on the fast cores.
    fn keep_on(&mut self, pids: &BTreeSet<u32>, cores: &Cores) -> Result<()> {
        if self.placed != cores.fast_ids {
            self.placed = cores.fast_ids.clone();
            self.save()?;
        }
        pids.difference(&self.placed_already).for_each(|pid| move_threads(*pid, &cores.all, &cores.fast));
        self.placed_already.clone_from(pids);
        Ok(())
    }

    /// Lets them use every core again.
    fn anywhere(&mut self, all: &libc::cpu_set_t) -> Result<()> {
        self.placed_already.clear();
        if !self.placed.is_empty() {
            let from = cores::set(&self.placed);
            for pid in self.marked() {
                move_threads(pid, &from, all);
            }
            self.placed = vec![];
            self.save()?;
        }
        Ok(())
    }

    /// Every process that carries the mark. It is passed on to all that a program starts,
    /// also to what has since been cut loose from it. Without marks, any could be one.
    fn marked(&self) -> Vec<u32> {
        let all = Processes::now();
        match self.mark {
            Some(mark) => all.pids().filter(|pid| mark_of(*pid) == Some(mark)).collect(),
            None => all.pids().collect(),
        }
    }

    fn mix_again(&mut self, all: &libc::cpu_set_t) -> Result<()> {
        self.anywhere(all)?;
        self.marked_already.clear();
        if self.mark.is_some() {
            // This thread has no mark, so what it hands on is none.
            for pid in self.marked() {
                let _ = core_sched(libc::PR_SCHED_CORE_SHARE_TO, pid, WHOLE_PROCESS);
            }
            self.mark = None;
            self.save()?;
        }
        Ok(())
    }

    fn undo(&mut self) -> Result<()> {
        self.using = vec![];
        let mut outcome = self.nobody_waits();
        outcome = outcome.and(self.mix_again(&all_cores()?));
        outcome = outcome.and(self.favour(&BTreeSet::new()));
        // What is left is the slice they are all in.
        for unit in self.memory.keys().cloned().collect::<Vec<_>>() {
            outcome = outcome.and(self.unprotect(&unit));
        }
        outcome.and(self.save())
    }
}

const WHOLE_PROCESS: libc::c_ulong = 1;

fn core_sched(what: libc::c_int, pid: u32, scope: libc::c_ulong) -> Result<()> {
    // SAFETY: these take only numbers.
    match unsafe { libc::prctl(libc::PR_SCHED_CORE, what, pid as libc::pid_t, scope, 0) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()).context("asking for core scheduling"),
    }
}

/// 0 is no mark. None if the process has gone, or the kernel has no such thing.
fn mark_of(pid: u32) -> Option<u64> {
    let mut mark = 0u64;
    // SAFETY: the kernel writes 64 bits to the place given.
    let failed = unsafe {
        libc::prctl(libc::PR_SCHED_CORE, libc::PR_SCHED_CORE_GET, pid as libc::pid_t, 0, &mut mark as *mut u64)
    };
    (failed == 0).then_some(mark)
}

fn all_cores() -> Result<libc::cpu_set_t> {
    placement(0).context("asking which cores may be used")
}

/// Every core this may use, and the fast ones of them.
struct Cores {
    all: libc::cpu_set_t,
    fast: libc::cpu_set_t,
    fast_ids: Vec<usize>,
    count: usize,
    /// Some are clearly slower, so it matters which.
    differ: bool,
}

impl Cores {
    fn read(history: &Path) -> Result<Cores> {
        let all = all_cores()?;
        // Without a history there is still the rating.
        let speeds = crate::history::History::load(history).map(|h| h.core_speeds()).unwrap_or_default();
        // SAFETY: only looks at bits within the set.
        let mine = |cpu: &usize| *cpu < libc::CPU_SETSIZE as usize && unsafe { libc::CPU_ISSET(*cpu, &all) };
        let fast: Vec<usize> =
            cores::fast(&cores::read(Path::new("/")), &speeds).into_iter().filter(mine).collect();
        let count = (0..libc::CPU_SETSIZE as usize).filter(mine).count();
        let differ = !fast.is_empty() && fast.len() < count;
        Ok(Cores { all, fast: cores::set(&fast), fast_ids: fast, count, differ })
    }
}

/// Gives running programs a unit of their own. systemd lets users do this with theirs.
fn give_unit(slice: &str, pids: &[u32], name: &str) -> Result<()> {
    use zbus::zvariant::Value;
    let first = pids.first().context("it has ended")?;
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let unit = format!("app-whittle-{safe}-{first}.scope");
    let properties: Vec<(&str, Value)> = vec![
        ("PIDs", Value::from(pids.to_vec())),
        ("Slice", Value::from(slice)),
        ("Description", Value::from(name)),
        ("CollectMode", Value::from("inactive-or-failed")),
    ];
    let others: Vec<(&str, Vec<(&str, Value)>)> = vec![];
    // The way systemctl goes. systemd can drop off the message bus, and a question to it there
    // is then never answered.
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let mut socket = std::os::unix::net::UnixStream::connect(Path::new(&runtime).join("systemd/private"))?;
    let call = zbus::Message::method_call("/org/freedesktop/systemd1", "StartTransientUnit")?
        .interface("org.freedesktop.systemd1.Manager")?
        .with_flags(zbus::message::Flags::NoReplyExpected)?
        .build(&(unit.as_str(), "fail", properties, others))?;
    // Who it is, the way D-Bus has it: the user's number in digits, as hex. zbus itself can't
    // talk here, since it does not accept the name systemd answers with.
    let user: String = unsafe { libc::getuid() }.to_string().bytes().map(|b| format!("{b:02x}")).collect();
    socket.write_all(format!("\0AUTH EXTERNAL {user}\r\nBEGIN\r\n").as_bytes())?;
    socket.write_all(call.data())?;
    let begun = Instant::now();
    while !group_of(*first).is_some_and(|group| group.ends_with(&unit)) {
        ensure!(begun.elapsed() < Duration::from_secs(1), "systemd did not move it");
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// The control group a process is in.
fn group_of(pid: u32) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    // On systems that still have the older kind there are more lines.
    let path = text.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// The processes in a control group, not counting groups below it.
fn members(group: &Path) -> Vec<u32> {
    let list = fs::read_to_string(group.join("cgroup.procs")).unwrap_or_default();
    list.lines().filter_map(|pid| pid.parse().ok()).collect()
}

/// Moves the threads that are placed exactly so. Any placed otherwise had a reason.
fn move_threads(pid: u32, from: &libc::cpu_set_t, to: &libc::cpu_set_t) {
    each_thread(pid, |thread| {
        // SAFETY: only compares two sets.
        placement(thread).is_some_and(|now| unsafe { libc::CPU_EQUAL(&now, from) }) && place(thread, to).is_ok()
    });
}

/// Goes through a process's threads. `change` says whether it changed anything.
fn each_thread(pid: u32, change: impl Fn(u32) -> bool) {
    // Again if it did, since one may have started another meanwhile, which then has what
    // its parent had.
    for _ in 0..5 {
        let mut changed = false;
        for thread in fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
            if let Some(thread) = thread.file_name().to_str().and_then(|n| n.parse().ok()) {
                changed |= change(thread);
            }
        }
        if !changed {
            break;
        }
    }
}

const ONE_THREAD: libc::c_int = 1;

/// A thread's place in line for the disk. 0 is the usual one, and None that it has gone.
fn in_line(thread: u32) -> Option<libc::c_int> {
    // SAFETY: takes only numbers.
    let place = unsafe { libc::syscall(libc::SYS_ioprio_get, ONE_THREAD, thread as libc::c_int) };
    libc::c_int::try_from(place).ok().filter(|place| *place >= 0)
}

fn line_up(thread: u32, place: libc::c_int) -> bool {
    // SAFETY: takes only numbers.
    unsafe { libc::syscall(libc::SYS_ioprio_set, ONE_THREAD, thread as libc::c_int, place) == 0 }
}

/// How long each disk has been working since startup, in milliseconds. The kernel's own
/// count of time spent waiting (`/proc/pressure/io`) is no use here: it is an average over
/// the busy cores, so work on others hides it.
fn disk_work() -> HashMap<String, u64> {
    work_in(&fs::read_to_string("/proc/diskstats").unwrap_or_default())
}

fn work_in(stats: &str) -> HashMap<String, u64> {
    stats
        .lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let name = words.get(2)?;
            // These are memory, or files on another disk.
            if ["zram", "ram", "loop"].iter().any(|kind| name.starts_with(kind)) {
                return None;
            }
            Some((name.to_string(), words.get(12)?.parse().ok()?))
        })
        .collect()
}

/// How much of the time the busiest disk was working.
fn disk_share(before: &HashMap<String, u64>, now: &HashMap<String, u64>, seconds: f64) -> f64 {
    let most = now.iter().filter_map(|(disk, work)| Some(work.saturating_sub(*before.get(disk)?))).max();
    most.unwrap_or(0) as f64 / 1e3 / seconds
}

/// How much each process has read and written.
#[derive(Default)]
struct Disk(HashMap<u32, u64>);

impl Disk {
    /// Those that used the disk a lot since the last look, except these.
    fn heavy(&mut self, all: &Processes, except: impl Fn(u32) -> bool) -> Vec<u32> {
        let mut now = HashMap::new();
        for pid in all.pids() {
            // Fails for other users' processes. What a child used counts for its parent once
            // it ends, so a script that starts many small programs is seen too.
            if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/io")) {
                now.insert(pid, disk_use(&text));
            }
        }
        let before = std::mem::replace(&mut self.0, now);
        let much = |(pid, used): (&u32, &u64)| {
            before.get(pid).is_some_and(|b| used.saturating_sub(*b) >= HEAVY).then_some(*pid)
        };
        self.0
            .iter()
            .filter_map(much)
            .filter(|pid| !except(*pid))
            .collect()
    }
}

fn disk_use(text: &str) -> u64 {
    text.lines()
        .filter_map(|l| l.strip_prefix("read_bytes: ").or(l.strip_prefix("write_bytes: ")))
        .filter_map(|n| n.trim().parse::<u64>().ok())
        .sum()
}

/// How much memory the kernel lets this slice protect: the least that any above it may.
fn allowed_memory(slice: &Path) -> u64 {
    slice
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != Path::new("/sys/fs/cgroup"))
        .map(|dir| match fs::read_to_string(dir.join("memory.min")).as_deref().map(str::trim) {
            Ok("max") => u64::MAX,
            Ok(bytes) => bytes.parse().unwrap_or(0),
            Err(_) => 0,
        })
        .min()
        .unwrap_or(0)
}

/// Where a unit's control group is.
fn folder_of(unit: &str) -> Result<PathBuf> {
    let path = systemctl(&["show", "--property=ControlGroup", "--value", "--", unit])?;
    ensure!(path.len() > 1, "{unit} is not running");
    Ok(PathBuf::from(format!("/sys/fs/cgroup{path}")))
}

fn set(unit: &str, property: &str, value: &str) -> Result<()> {
    systemctl(&["set-property", "--runtime", "--", unit, &format!("{property}={value}")]).map(drop)
}

fn watch(slice: &str, mut changes: Changes, history: &Path, put_away_after: Duration, own_core: OwnCore) -> Result<()> {
    let desktop = Desktop::find()?;
    println!("Asking {} which window is in use", desktop.name);
    // Where the programs are that can be given a share. None can without systemd.
    let managed = has_systemd();
    let root = match managed {
        true => {
            systemctl(&["start", "--", slice])?;
            folder_of(slice)?
        }
        false => PathBuf::from("/nowhere"),
    };
    let cores = Cores::read(history)?;
    // SAFETY: only asks for a number.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;

    // Something left by one that could not clean up is put back first.
    changes.undo()?;
    // Leaves some for the rest of the session, such as the desktop itself.
    changes.protect = allowed_memory(&root) / 5 * 4;
    // Everything above the program has to be protected as well for it to count.
    if changes.protect > 0 {
        changes.protect(slice, &root)?;
    }
    changes.slice = root.clone();
    if let Some(me) = program_of(&root, std::process::id()) {
        // Or this would be swapped out when it is needed. Ends with the service.
        let _ = fs::write(root.join(me).join("memory.min"), changes.protect.to_string());
    }

    changes.scheduler = Scheduler::read(Path::new(SCHEDULERS));
    if changes.scheduler != Scheduler::Kernel {
        println!("{}", changes.scheduler.describe());
    }

    let left = (managed && !put_away_after.is_zero()).then(|| idle::start(root.clone(), put_away_after));
    let news = desktop.follow();
    let mut sound = Sound::new(root.clone());
    let mut all = Processes::default();
    let mut looks = 0u32;
    let mut speed = Speed { when: own_core, slow: None };
    let (mut others, mut itself, mut disk) = (Busy::default(), Busy::default(), Busy::default());
    let (mut uses, mut worked) = (Disk::default(), disk_work());
    let mut apart = true; // Until the kernel says it cannot.
    let mut front = Front::default();
    let mut session = Session::default();
    let (mut looked, mut before) = (Instant::now(), total_time()?.0);
    loop {
        let tick = if others.now || itself.now || disk.now { LOOK } else { TICK };
        if let Some(now) = latest(&news, tick.saturating_sub(looked.elapsed()))? {
            // Most changes are only to a title. No window at all means a menu or an empty
            // screen, and says nothing about what is wanted next.
            if !now.is_empty() && now != front.window {
                let last = std::mem::replace(&mut front, Front::new(&root, now, &mut all));
                if managed && !front.pids.is_empty() && front.units.is_empty() {
                    front.move_out(&root, slice);
                }
                if let Some(left) = &left {
                    left.turn(last.units, front.units.iter().cloned());
                }
                itself = Busy::default();
                let mut using: Vec<String> = front.pids.iter().map(|pid| name_of(*pid)).collect();
                using.dedup();
                changes.using = using;
                changes.save()?;
                if front.pids.is_empty() {
                    // It could be any of them.
                    changes.nobody_waits()?;
                }
                changes.stop_waiting(front.family.iter().copied());
                changes.favour(&front.units)?;
                changes.mix_again(&cores.all)?;
                if others.now {
                    separate(&mut changes, &front, &cores, true, &mut apart)?;
                }
                (looked, before, worked) = (Instant::now(), total_time()?.0, disk_work());
            }
        }
        let tick = if others.now || itself.now || disk.now { LOOK } else { TICK };
        if looked.elapsed() < tick {
            continue;
        }
        let ((now, started), seconds) = (total_time()?, looked.elapsed().as_secs_f64());
        let whole = seconds * ticks * cores.count as f64;
        let used = now.saturating_sub(before) as f64 / whole;
        // One can come and go at any time.
        let scheduler = Scheduler::read(Path::new(SCHEDULERS));
        if scheduler != changes.scheduler {
            println!("{}", scheduler.describe());
            changes.scheduler = scheduler;
            changes.mix_again(&cores.all)?;
            changes.favour(&BTreeSet::new())?;
            changes.favour(&front.units)?;
        }
        (looked, before) = (Instant::now(), now);
        let earlier = std::mem::replace(&mut worked, disk_work());
        let was_waiting = disk.now;
        disk.step(disk_share(&earlier, &worked, seconds));

        // Looking at every process takes some work, so not while little is going on.
        let was = (others.now, itself.now);
        let look = used >= 0.10 || others.now || itself.now || disk.now || front.looks >= 20;
        if look {
            all.look(started);
            looks += 1;
            if looks.is_multiple_of(10) {
                // In case one has undone it by itself.
                changes.marked_already.clear();
                changes.placed_already.clear();
            }
        }
        let mine = if look {
            (front.look(&all) as f64 / whole).min(used)
        } else {
            front.looks += 1;
            0.0
        };
        others.step(used - mine);
        itself.step(mine);
        if others.now != was.0 {
            println!("Others are {}", if others.now { "busy" } else { "calm" });
        }
        if !front.pids.is_empty() && (others.now || itself.now || disk.now) {
            // It may have started programs since, and others may have begun to play.
            front.find_units(&root);
            if managed && others.now {
                if front.crowded {
                    front.move_out(&root, slice);
                }
                session.move_busy(&front, slice, &all);
            }
            changes.favour(&front.units.union(&sound.programs()).cloned().collect())?;
        }
        if others.now {
            // It can change at any time, with the power mode or with heat.
            if (!was.0 || looks.is_multiple_of(10)) && changes.scheduler == Scheduler::Kernel {
                speed.look(&cores);
                changes.shares_core = speed.slow == Some(false);
            }
            separate(&mut changes, &front, &cores, !itself.now, &mut apart)?;
        } else if was.0 {
            changes.mix_again(&cores.all)?;
            changes.favour(&front.units)?;
        }
        if disk.now && !front.pids.is_empty() {
            if !was_waiting {
                println!("The disk is busy: others that use it a lot wait their turn");
            }
            let units: BTreeSet<String> = front.units.union(&sound.programs()).cloned().collect();
            let goes_first = |pid: u32| {
                front.family.contains(&pid)
                    || sound.pids.contains(&pid)
                    || program_of(&root, pid).is_some_and(|unit| units.contains(&unit))
            };
            changes.wait_for_disk(&uses.heavy(&all, goes_first))?;
            // One that waits may have begun to play.
            changes.stop_waiting(uses.0.keys().copied().filter(|pid| goes_first(*pid)));
        } else if was_waiting && !disk.now {
            println!("The disk is calm");
            changes.nobody_waits()?;
            uses = Disk::default();
        }
    }
}

/// The last thing the desktop said, if it says anything before the time is up.
fn latest(news: &std::sync::mpsc::Receiver<Result<Window>>, wait: Duration) -> Result<Option<Window>> {
    let mut last = match news.recv_timeout(wait) {
        Ok(window) => window?,
        Err(RecvTimeoutError::Timeout) => return Ok(None),
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!("the desktop has gone"),
    };
    while let Ok(newer) = news.try_recv() {
        last = newer?;
    }
    Ok(Some(last))
}

/// Keeps others off the cores the program in use runs on. `few` says that it needs no more
/// than the fast ones.
fn separate(changes: &mut Changes, front: &Front, cores: &Cores, few: bool, apart: &mut bool) -> Result<()> {
    if front.units.is_empty() || front.crowded || changes.shares_core || changes.scheduler != Scheduler::Kernel {
        return changes.mix_again(&cores.all);
    }
    if *apart {
        if let Err(e) = changes.keep_apart(&front.family) {
            // Not one that runs two threads on a core, or a kernel built without it.
            println!("Going on without core scheduling: {e:#}");
            *apart = false;
        }
    }
    match cores.differ && few {
        true => changes.keep_on(&front.family, cores),
        false => changes.anywhere(&cores.all),
    }
}

/// Processor time used by everything since startup, in ticks, and how many processes and
/// threads were started.
fn total_time() -> Result<(u64, Option<u64>)> {
    let stat = fs::read_to_string("/proc/stat").context("reading /proc/stat")?;
    let busy = stat.lines().next().and_then(|l| cores::busy_of(l.strip_prefix("cpu")?));
    let started = stat.lines().find_map(|l| l.strip_prefix("processes ")?.parse().ok());
    Ok((busy.context("unexpected contents in /proc/stat")?.0, started))
}

/// The program in use, with everything it started. A terminal's shells can be programs of
/// their own, and a build running there is what you are watching.
#[derive(Default)]
struct Front {
    window: Window,
    /// None as well if there is no telling whose window it is.
    pids: Vec<u32>,
    family: BTreeSet<u32>,
    units: BTreeSet<String>,
    time: u64,
    looks: u32,
    /// Something else in its unit is busy, so a share for the unit would favour that as well.
    crowded: bool,
    /// Processor time of everything else in its units at the last look.
    beside: HashMap<u32, u64>,
    /// It cannot have a unit of its own.
    stuck: bool,
}

impl Front {
    fn new(root: &Path, window: Window, all: &mut Processes) -> Front {
        // Stands in for every X11 program, and there is no telling which one is in use.
        let known = |pid: &u32| !name_of(*pid).to_lowercase().starts_with("xwayland");
        let pids = window.iter().copied().filter(known).collect();
        let mut front = Front { window, pids, ..Front::default() };
        all.look(None);
        front.look(all);
        front.find_units(root);
        front
    }

    /// Finds the family again, and gives the processor time it used since the last look.
    /// What a child used counts for its parent once it ends, so nothing is lost.
    fn look(&mut self, all: &Processes) -> u64 {
        self.looks = 0;
        if self.pids.is_empty() {
            return 0;
        }
        self.family = family(all, &self.pids);
        let beside: HashMap<u32, u64> = match self.units.is_empty() {
            true => HashMap::new(),
            false => {
                let groups: BTreeSet<PathBuf> = self.pids.iter().filter_map(|pid| group_of(*pid)).collect();
                groups
                    .iter()
                    .flat_map(|group| members(group))
                    .filter(|pid| !self.family.contains(pid))
                    .filter_map(|pid| Some((pid, all.time(pid)?)))
                    .collect()
            }
        };
        let used = |(pid, now): (&u32, &u64)| now.saturating_sub(*self.beside.get(pid).unwrap_or(now));
        self.crowded = beside.iter().map(used).sum::<u64>() >= BUSY_TICKS;
        self.beside = beside;
        let time: u64 = self.family.iter().filter_map(|pid| all.time(*pid)).sum();
        time.saturating_sub(std::mem::replace(&mut self.time, time))
    }

    /// Into a unit of its own, with everything it started that is in the same one.
    fn move_out(&mut self, root: &Path, slice: &str) {
        for pid in self.pids.clone() {
            let group = group_of(pid);
            let pids = same_group(&Processes::now(), pid);
            // A service ends when its main process leaves.
            let main = group.as_deref().and_then(|g| g.file_name()?.to_str()).filter(|unit| unit.ends_with(".service"));
            let main = main.and_then(|unit| systemctl(&["show", "--property=MainPID", "--value", "--", unit]).ok());
            let is_main = main.and_then(|m| m.parse().ok()).is_some_and(|m: u32| pids.contains(&m));
            if self.stuck || is_main {
                self.stuck = true;
                continue;
            }
            match give_unit(slice, &pids, &name_of(pid)) {
                Ok(()) => println!("Gave {} a unit of its own", name_of(pid)),
                Err(e) => {
                    println!("Could not give {} a unit of its own: {e:#}", name_of(pid));
                    self.stuck = true;
                }
            }
        }
        self.crowded = self.stuck && self.crowded;
        self.beside = HashMap::new();
        self.find_units(root);
    }

    fn find_units(&mut self, root: &Path) {
        self.units = self.family.iter().filter_map(|pid| program_of(root, *pid)).collect();
    }
}

/// A process and everything it started that is still in the same control group.
fn same_group(all: &Processes, pid: u32) -> Vec<u32> {
    let group = group_of(pid);
    let with_it = family(all, &[pid]).into_iter().filter(|p| *p != pid && group_of(*p) == group);
    std::iter::once(pid).chain(with_it).collect()
}

/// Processor time between two looks that makes something busy. There are 100 ticks a second on
/// nearly every machine, and a second between looks while it matters: a fifth of one core.
const BUSY_TICKS: u64 = 20;

/// What every window depends on, so not to be put behind the program in use.
const SHARED: &[&str] = &[
    "Xorg", "X", "Xwayland", "picom", "compton", "xcompmgr", "pipewire", "pipewire-pulse", "wireplumber",
    "pulseaudio", "jackd", "xfwm4", "marco", "metacity", "muffin", "cinnamon", "mutter", "gnome-shell", "compiz",
    "kwin_x11", "kwin_wayland", "openbox", "fluxbox", "blackbox", "icewm", "i3", "bspwm", "awesome", "dwm", "qtile",
    "herbstluftwm", "xmonad", "spectrwm", "jwm", "enlightenment", "lxqt-panel", "xfce4-panel", "xfdesktop",
];

/// The login session, where some desktops leave every program. Only root can set its share
/// against that of the user's units, so a job in it would get as much as all of them together.
/// What is busy there gets a unit of its own too.
#[derive(Default)]
struct Session {
    group: Option<PathBuf>,
    before: HashMap<u32, u64>,
    stuck: BTreeSet<u32>,
}

impl Session {
    fn move_busy(&mut self, front: &Front, slice: &str, all: &Processes) {
        let above: BTreeSet<u32> = front.pids.iter().flat_map(|pid| ancestors(all, *pid)).collect();
        let is_session = |group: &PathBuf| {
            let name = group.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("session-") && name.ends_with(".scope")
        };
        // The program in use has left it by now, but not what started it.
        if let Some(group) = above.iter().filter_map(|pid| group_of(*pid)).find(is_session) {
            self.group = Some(group);
        }
        let Some(session) = &self.group else { return };
        let inside: HashMap<u32, u64> =
            members(session).into_iter().filter_map(|pid| Some((pid, all.time(pid)?))).collect();
        let busy = |(pid, now): (&u32, &u64)| {
            self.before.get(pid).is_some_and(|before| now.saturating_sub(*before) >= BUSY_TICKS).then_some(*pid)
        };
        let tops: BTreeSet<u32> = inside.iter().filter_map(busy).map(|pid| top_of(all, pid, &inside, &above)).collect();
        for top in tops {
            let pids = same_group(all, top);
            let shared = |pid: &u32| SHARED.contains(&name_of(*pid).as_str());
            if above.contains(&top) || self.stuck.contains(&top) || pids.iter().any(|p| front.family.contains(p) || shared(p)) {
                continue;
            }
            match give_unit(slice, &pids, &name_of(top)) {
                Ok(()) => println!("Gave {}, which is busy, a unit of its own", name_of(top)),
                Err(e) => {
                    println!("Could not give {} a unit of its own: {e:#}", name_of(top));
                    self.stuck.insert(top);
                }
            }
        }
        self.before = inside;
    }
}

fn ancestors(all: &Processes, pid: u32) -> Vec<u32> {
    let mut above = vec![];
    let mut at = pid;
    while let Some(parent) = all.parents.get(&at).copied().filter(|p| *p > 1 && !above.contains(p)) {
        at = parent;
        above.push(at);
    }
    above
}

/// The whole program a process is part of: the furthest up in the session that did not also
/// start the program in use, as the desktop did.
fn top_of(all: &Processes, pid: u32, inside: &HashMap<u32, u64>, above: &BTreeSet<u32>) -> u32 {
    let up = ancestors(all, pid);
    up.into_iter().take_while(|p| inside.contains_key(p) && !above.contains(p)).last().unwrap_or(pid)
}

/// The programs that are running, without the kernel's own threads, and what started each.
/// Going through all of them is most of what watching costs, so what is known is kept.
#[derive(Default)]
pub struct Processes {
    parents: HashMap<u32, u32>,
    /// The kernel's own threads, which are more than half on many machines.
    kernel: HashSet<u32>,
    /// How many had been started by the last look.
    started: Option<u64>,
}

impl Processes {
    pub fn now() -> Processes {
        let mut all = Processes::default();
        all.look(None);
        all
    }

    /// Finds what is new. `started` is the kernel's count of all that were ever started, and
    /// while that is the same there can be nothing. Some may have ended then.
    fn look(&mut self, started: Option<u64>) {
        if started.is_some() && started == self.started {
            return;
        }
        self.started = started;
        let there: HashSet<u32> = fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect();
        self.kernel.retain(|pid| there.contains(pid));
        self.parents.retain(|pid, _| there.contains(pid));
        // One whose parent has ended was given another.
        let known: HashSet<u32> = self.parents.keys().copied().collect();
        self.parents.retain(|_, parent| *parent == 0 || known.contains(parent));
        for pid in there {
            if self.kernel.contains(&pid) || self.parents.contains_key(&pid) {
                continue;
            }
            match Stat::of(pid) {
                Some(stat) if stat.kernel => drop(self.kernel.insert(pid)),
                Some(stat) => drop(self.parents.insert(pid, stat.parent)),
                None => {}
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.parents.iter().map(|(pid, parent)| (*pid, *parent))
    }

    fn pids(&self) -> impl Iterator<Item = u32> + '_ {
        self.parents.keys().copied()
    }

    /// Processor time used by one, and by the children it has seen end, in ticks.
    fn time(&self, pid: u32) -> Option<u64> {
        self.parents.get(&pid)?;
        Some(Stat::of(pid)?.time)
    }
}

struct Stat {
    parent: u32,
    kernel: bool,
    time: u64,
}

impl Stat {
    fn of(pid: u32) -> Option<Stat> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name comes in brackets and may hold anything, so count from its end.
        let (_, rest) = stat.rsplit_once(')')?;
        let words: Vec<&str> = rest.split_whitespace().collect();
        Some(Stat {
            parent: words.get(1)?.parse().ok()?,
            kernel: words.get(6)?.parse::<u32>().ok()? & 0x0020_0000 != 0,
            time: words.iter().skip(11).take(4).filter_map(|t| t.parse::<u64>().ok()).sum(),
        })
    }
}

/// These and everything they started that is still running.
fn family(all: &Processes, of: &[u32]) -> BTreeSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (child, parent) in all.iter() {
        children.entry(parent).or_default().push(child);
    }
    let (mut todo, mut found) = (of.to_vec(), BTreeSet::new());
    while let Some(pid) = todo.pop() {
        if found.insert(pid) {
            todo.extend(children.remove(&pid).unwrap_or_default());
        }
    }
    found
}

/// Which program in the slice a process belongs to.
fn program_of(root: &Path, pid: u32) -> Option<String> {
    let path = group_of(pid)?;
    let first = path.strip_prefix(root).ok()?.components().next()?;
    first.as_os_str().to_str().map(String::from)
}

/// Programs playing or recording sound.
struct Sound {
    root: PathBuf,
    pids: BTreeSet<u32>,
    /// Kept up to date by a thread of its own.
    now: Arc<Mutex<BTreeSet<u32>>>,
    pipewire: Option<Child>,
    asked: Option<Instant>,
}

impl Sound {
    fn new(root: PathBuf) -> Sound {
        Sound { root, pids: BTreeSet::new(), now: Arc::default(), pipewire: None, asked: None }
    }

    fn programs(&mut self) -> BTreeSet<String> {
        if self.pipewire.as_mut().is_none_or(|p| !matches!(p.try_wait(), Ok(None))) {
            // It may not be there at all, so not every time.
            if self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                self.asked = Some(Instant::now());
                self.pipewire = self.listen();
            }
        }
        self.pids = self.now.lock().expect("nothing panics with it").clone();
        self.pids.iter().filter_map(|pid| program_of(&self.root, *pid)).collect()
    }

    /// Has PipeWire tell of every change. Asking for it all again takes far more work.
    fn listen(&self) -> Option<Child> {
        let mut command = Command::new("pw-dump");
        command.arg("--monitor").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        // SAFETY: only has the kernel end it when this ends, however that comes about.
        unsafe {
            command.pre_exec(|| match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            })
        };
        let mut child = command.spawn().ok()?;
        let said = BufReader::new(child.stdout.take()?);
        let now = self.now.clone();
        let (first, begun) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut all = HashMap::new();
            for things in serde_json::Deserializer::from_reader(said).into_iter::<Vec<Thing>>() {
                let Ok(things) = things else { break };
                heard(&mut all, things);
                *now.lock().expect("nothing panics with it") = sound_processes(&all);
                let _ = first.send(());
            }
            now.lock().expect("nothing panics with it").clear();
        });
        // The first time it tells of everything there is.
        let _ = begun.recv_timeout(Duration::from_millis(500));
        Some(child)
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        if let Some(child) = &mut self.pipewire {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Something PipeWire knows, with only what matters here.
#[derive(Deserialize)]
struct Thing {
    id: u64,
    /// None once it is gone.
    info: Option<Info>,
}

#[derive(Deserialize)]
struct Info {
    state: Option<String>,
    props: Option<Props>,
}

#[derive(Default, Deserialize)]
struct Props {
    #[serde(rename = "media.class")]
    class: Option<Value>,
    #[serde(rename = "application.process.id")]
    pid: Option<Value>,
    #[serde(rename = "client.id")]
    client: Option<Value>,
}

fn heard(all: &mut HashMap<u64, Info>, things: Vec<Thing>) {
    for thing in things {
        match thing.info {
            Some(info) => drop(all.insert(thing.id, info)),
            None => drop(all.remove(&thing.id)),
        }
    }
}

fn sound_processes(all: &HashMap<u64, Info>) -> BTreeSet<u32> {
    let pid_of = |props: &Props| props.pid.as_ref()?.as_u64().and_then(|p| u32::try_from(p).ok());
    all.values()
        .filter(|node| node.state.as_deref() == Some("running"))
        .filter_map(|node| node.props.as_ref())
        .filter(|props| {
            let class = props.class.as_ref().and_then(Value::as_str).unwrap_or("");
            class.starts_with("Stream/") && class.ends_with("/Audio")
        })
        .filter_map(|props| {
            // Some name their process themselves, others only through their connection.
            pid_of(props).or_else(|| pid_of(all.get(&props.client.as_ref()?.as_u64()?)?.props.as_ref()?))
        })
        .collect()
}

/// A unit's name without systemd's escapes, such as `\x2d` for a dash.
pub fn readable(unit: &str) -> String {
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

    #[test]
    fn busy_starts_at_once_and_ends_slowly() {
        let mut b = Busy::default();
        assert!(!b.step(0.2));
        assert!(b.step(0.3));
        assert!(b.step(0.2), "in between it stays as it is");
        assert!((0..9).all(|_| b.step(0.01)));
        assert!(!b.step(0.01));
        assert!(!b.step(0.2));
    }

    #[test]
    fn a_family_is_all_that_came_from_it() {
        let all = Processes { parents: [(1, 0), (5, 1), (6, 5), (7, 6), (8, 1)].into(), ..Default::default() };
        assert_eq!(family(&all, &[5]), BTreeSet::from([5, 6, 7]));
        assert_eq!(family(&all, &[99]), BTreeSet::from([99]));
    }

    #[test]
    fn cores_are_slow_when_a_frame_hardly_fits() {
        let speed = |slow| Speed { when: OwnCore::Auto, slow };
        assert!(!speed(None).judge(6e-3) && speed(None).judge(13e-3));
        assert!(!speed(Some(false)).judge(7e-3) && speed(Some(true)).judge(7e-3), "not back and forth");
        assert!(!speed(Some(true)).judge(6e-3));
    }

    #[test]
    fn processes_come_and_go() {
        let me = std::process::id();
        let mut all = Processes::now();
        assert!(all.time(me).is_some());
        assert!(!all.pids().any(|pid| pid == 2), "the kernel's own are left out");
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        all.look(None);
        assert_eq!(all.parents.get(&child.id()), Some(&me));
        // Whatever was wrong about where it came from is put right once that is gone.
        all.parents.insert(child.id(), u32::MAX);
        all.look(None);
        assert_eq!(all.parents.get(&child.id()), Some(&me));
        child.kill().unwrap();
        child.wait().unwrap();
        all.look(Some(1));
        assert!(all.time(child.id()).is_none());
        all.parents.clear();
        all.look(Some(1));
        assert_eq!(all.pids().count(), 0, "nothing was started, so there is nothing to look for");
    }

    #[test]
    fn a_program_ends_where_the_desktop_begins() {
        // 10 is the desktop, 20 a terminal with a shell and a build, 30 the program in use.
        let parents = [(10, 1), (20, 10), (21, 20), (22, 21), (30, 10), (40, 1)];
        let all = Processes { parents: parents.into(), ..Default::default() };
        let mut inside: HashMap<u32, u64> = parents.map(|(pid, _)| (pid, 0)).into();
        let above: BTreeSet<u32> = ancestors(&all, 30).into_iter().collect();
        assert_eq!(above, BTreeSet::from([10]));
        assert_eq!(top_of(&all, 22, &inside, &above), 20);
        assert_eq!(top_of(&all, 40, &inside, &above), 40);
        // The terminal has a unit of its own already.
        inside.remove(&20);
        assert_eq!(top_of(&all, 22, &inside, &above), 21);
    }

    #[test]
    fn tells_schedulers_apart() {
        let folder = std::env::temp_dir().join(format!("whittle-scheduler-{}", std::process::id()));
        fs::create_dir_all(folder.join("root")).unwrap();
        // A kernel without any support for others.
        assert_eq!(Scheduler::read(&folder), Scheduler::Kernel);
        fs::write(folder.join("state"), "enabled\n").unwrap();
        fs::write(folder.join("root/ops"), "flash_1.1.5_x86_64_unknown_linux_gnu\n").unwrap();
        assert_eq!(Scheduler::read(&folder), Scheduler::TakesShares("flash".into()));
        fs::write(folder.join("root/ops"), "lavd_1.1.5_x86_64_unknown_linux_gnu\n").unwrap();
        assert_eq!(Scheduler::read(&folder), Scheduler::Other("lavd".into()));
        fs::write(folder.join("state"), "disabled\n").unwrap();
        assert_eq!(Scheduler::read(&folder), Scheduler::Kernel);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn notes_survive_and_vanish_when_empty() {
        let dir = std::env::temp_dir().join(format!("whittle-focus-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut c = Changes::load(&dir).unwrap();
        c.shares.insert("a.scope".into(), "300".into());
        c.mark = Some(u64::MAX);
        c.save().unwrap();
        let mut again = Changes::load(&dir).unwrap();
        assert_eq!((again.shares["a.scope"].as_str(), again.mark, again.placed.len()), ("300", Some(u64::MAX), 0));
        (again.shares, again.mark) = (BTreeMap::new(), None);
        again.save().unwrap();
        assert!(!dir.join("whittle-focus.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_who_makes_sound() {
        let mut all = HashMap::new();
        let said = serde_json::from_str(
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
        heard(&mut all, said);
        assert_eq!(sound_processes(&all), BTreeSet::from([70, 90]));
        // Then one stops, one begins, and one is gone.
        let change = r#"[{"id": 1, "info": {"state": "idle", "props": {"media.class": "Stream/Output/Audio", "client.id": 7}}},
            {"id": 2, "info": {"state": "running", "props": {"media.class": "Stream/Output/Audio", "client.id": 8}}},
            {"id": 3, "info": null}]"#;
        heard(&mut all, serde_json::from_str(change).unwrap());
        assert_eq!(sound_processes(&all), BTreeSet::from([80]));
    }

    #[test]
    fn counts_what_reached_the_disk() {
        let text = "rchar: 900\nwchar: 800\nsyscr: 7\nread_bytes: 4096\nwrite_bytes: 100\ncancelled_write_bytes: 50\n";
        assert_eq!(disk_use(text), 4196);
    }

    #[test]
    fn sees_how_busy_the_busiest_disk_is() {
        let stats = |sda, zram| {
            work_in(&format!(
                " 8 0 sda 1 2 3 4 5 6 7 8 0 {sda} 11 0 0 0 0 0 0\n 8 16 sdb 1 2 3 4 5 6 7 8 0 50 11\n 252 0 zram0 1 2 3 4 5 6 7 8 0 {zram} 11"
            ))
        };
        assert_eq!(disk_share(&stats(100, 0), &stats(600, 990), 1.0), 0.5);
        assert_eq!(disk_share(&HashMap::new(), &stats(600, 0), 1.0), 0.0, "one just plugged in");
    }

    #[test]
    fn notes_of_an_older_version_can_be_undone() {
        let old: Changes = serde_json::from_str(r#"{"shares":{"a.scope":""},"mark":null,"placed":[]}"#).unwrap();
        assert!(old.memory.is_empty() && !old.disk);
    }

    #[test]
    fn unit_names_are_readable() {
        assert_eq!(readable(r"app-nm\x2dapplet@autostart.service"), "app-nm-applet@autostart.service");
        assert_eq!(readable(r"odd\xzz\x"), r"odd\xzz\x");
    }
}
