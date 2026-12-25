//! Keeps the program you are using smooth while others work.
//!
//! For the processor, three things together, which each do little alone:
//!
//! - It gets a hundred times the usual share of the processor, from the moment you turn to
//!   it. KDE's foreground booster does the same.
//! - While others keep the processor busy, nothing else runs on the other half of its core.
//!   The kernel calls this core scheduling. The other half is free again whenever the
//!   program rests, so it costs the others next to nothing.
//! - Meanwhile it stays on the fast cores, unless it could use more than those.
//!
//! For the disk, others that read or write a lot wait their turn while it is busy. For the
//! memory, what the program in use holds stays, and others are swapped out instead. That
//! last one only works where root has once allowed it: see `systemd/focus-memory-*.conf`.
//!
//! Programs playing or recording sound go first too, or a busy program in front could make a
//! call stutter.
//!
//! systemd sets the share, in the user's own session, and a user may mark and place their
//! own programs, so none of this needs root. What was changed is noted before the change,
//! and systemd undoes it whenever the service ends, for any reason.

use crate::cores::{self, place, placement};
use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const UNIT: &str = "whittle-focus";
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

pub fn run(command: Focus, notes: Option<&Path>, history: &Path) -> Result<()> {
    let changes = || Changes::load(notes);
    match command {
        Focus::On => on(),
        Focus::Off => {
            ensure!(active(), "it is not on");
            systemctl(&["stop", UNIT])?;
            say!("Off. Everything is as it was.");
            Ok(())
        }
        Focus::Status => {
            if !active() {
                say!("Off. Turn it on with `whittle focus on`.");
                return Ok(());
            }
            let changes = changes()?;
            say!("On. {}", if changes.shares.is_empty() { "Nothing goes first right now." } else { "Going first:" });
            for unit in changes.shares.keys() {
                say!("  {}", readable(unit));
            }
            if changes.mark.is_some() {
                say!("\nOthers are busy, so nothing shares a core with the program in use.");
            }
            if changes.disk {
                say!("\nThe disk is busy, so others that use it a lot wait their turn.");
            }
            if changes.memory.is_empty() {
                say!("\nIts memory is not protected, which needs root once. See the README.");
            }
            say!("\nWhat it did: journalctl --user -u {UNIT}");
            Ok(())
        }
        Focus::Watch { slice } => watch(&slice, changes()?, history),
        Focus::Undo => changes()?.undo(),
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
    say!("On until you log out. The program you are using now goes first.");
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
}

impl Changes {
    /// From the folder given, or the one that is emptied when you log out.
    fn load(dir: Option<&Path>) -> Result<Changes> {
        let dir = match dir {
            Some(dir) => dir.to_path_buf(),
            None => std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?.into(),
        };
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
        if nothing && self.memory.is_empty() && !self.disk {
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
            if self.shares.contains_key(unit) {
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
            self.stop_waiting(processes().into_keys());
            self.disk = false;
            self.save()?;
        }
        Ok(())
    }

    /// Marks these, so that no unmarked program runs beside them on the same core.
    fn keep_apart(&mut self, pids: &BTreeSet<u32>) -> Result<()> {
        let new: Vec<u32> = pids.iter().copied().filter(|pid| mark_of(*pid) == Some(0)).collect();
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
        pids.iter().for_each(|pid| move_threads(*pid, &cores.all, &cores.fast));
        Ok(())
    }

    /// Lets them use every core again.
    fn anywhere(&mut self, all: &libc::cpu_set_t) -> Result<()> {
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
        let all = processes().into_keys();
        match self.mark {
            Some(mark) => all.filter(|pid| mark_of(*pid) == Some(mark)).collect(),
            None => all.collect(),
        }
    }

    fn mix_again(&mut self, all: &libc::cpu_set_t) -> Result<()> {
        self.anywhere(all)?;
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
        let mut outcome = self.nobody_waits();
        outcome = outcome.and(self.mix_again(&all_cores()?));
        outcome = outcome.and(self.favour(&BTreeSet::new()));
        // What is left is the slice they are all in.
        for unit in self.memory.keys().cloned().collect::<Vec<_>>() {
            outcome = outcome.and(self.unprotect(&unit));
        }
        outcome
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
    /// Those that used the disk a lot since the last look, out of the programs in the
    /// slice, except in these units.
    fn heavy(&mut self, root: &Path, except: &BTreeSet<String>) -> Vec<u32> {
        let mut now = HashMap::new();
        for pid in processes().into_keys() {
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
            .filter(|pid| program_of(root, *pid).is_some_and(|unit| !except.contains(&unit)))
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

fn watch(slice: &str, mut changes: Changes, history: &Path) -> Result<()> {
    let socket = socket()?;
    let root = folder_of(slice)?;
    let cores = Cores::read(history)?;
    // SAFETY: only asks for a number.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;

    // Something left by one that could not clean up is put back first.
    changes.undo()?;
    // Leaves some for the rest of the session, such as the desktop itself.
    changes.protect = allowed_memory(&root) / 5 * 4;
    // Everything above the program has to be protected as well for it to count.
    changes.protect(slice, &root)?;
    changes.slice = root.clone();
    if let Some(me) = program_of(&root, std::process::id()) {
        // Or this would be swapped out when it is needed. Ends with the service.
        let _ = fs::write(root.join(me).join("memory.min"), changes.protect.to_string());
    }

    let mut events = subscribe(&socket)?;
    let mut sound = Sound { root: root.clone(), programs: BTreeSet::new(), asked: None };
    let (mut others, mut itself, mut disk) = (Busy::default(), Busy::default(), Busy::default());
    let (mut uses, mut worked) = (Disk::default(), disk_work());
    let mut apart = true; // Until the kernel says it cannot.
    let mut front = Front::new(&root, in_use(&socket)?);
    let (mut looked, mut before) = (Instant::now(), total_time()?);
    changes.favour(&front.units)?;
    println!("Watching {}", root.display());
    loop {
        let tick = if others.now || itself.now || disk.now { LOOK } else { TICK };
        if changed(&mut events, tick.saturating_sub(looked.elapsed()))? {
            let now = in_use(&socket)?;
            // Most changes are only to a title. No window at all means a menu or an empty
            // screen, and says nothing about what is wanted next.
            if now.is_some() && now != front.window {
                front = Front::new(&root, now);
                itself = Busy::default();
                if front.units.is_empty() {
                    // It could be any of them.
                    changes.nobody_waits()?;
                }
                changes.stop_waiting(front.family.iter().copied());
                changes.favour(&front.units)?;
                changes.mix_again(&cores.all)?;
                if others.now {
                    separate(&mut changes, &front, &cores, true, &mut apart)?;
                }
                (looked, before, worked) = (Instant::now(), total_time()?, disk_work());
            }
        }
        let tick = if others.now || itself.now || disk.now { LOOK } else { TICK };
        if looked.elapsed() < tick {
            continue;
        }
        let (now, seconds) = (total_time()?, looked.elapsed().as_secs_f64());
        let whole = seconds * ticks * cores.count as f64;
        let used = now.saturating_sub(before) as f64 / whole;
        (looked, before) = (Instant::now(), now);
        let earlier = std::mem::replace(&mut worked, disk_work());
        let was_waiting = disk.now;
        disk.step(disk_share(&earlier, &worked, seconds));

        // Looking at every process takes some work, so not while little is going on.
        let was = (others.now, itself.now);
        let mine = if used >= 0.10 || others.now || itself.now || disk.now || front.looks >= 20 {
            (front.look() as f64 / whole).min(used)
        } else {
            front.looks += 1;
            0.0
        };
        others.step(used - mine);
        itself.step(mine);
        if others.now != was.0 {
            println!("{}", if others.now { "Others are busy: nothing shares a core with it" } else { "Others are calm" });
        }
        if front.pid.is_some() && (others.now || itself.now || disk.now) {
            // It may have started programs since, and others may have begun to play.
            front.find_units(&root);
            changes.favour(&front.units.union(sound.programs()).cloned().collect())?;
        }
        if others.now {
            separate(&mut changes, &front, &cores, !itself.now, &mut apart)?;
        } else if was.0 {
            changes.mix_again(&cores.all)?;
            changes.favour(&front.units)?;
        }
        if disk.now && !front.units.is_empty() {
            if !was_waiting {
                println!("The disk is busy: others that use it a lot wait their turn");
            }
            let first = front.units.union(sound.programs()).cloned().collect::<BTreeSet<_>>();
            changes.wait_for_disk(&uses.heavy(&root, &first))?;
            // One that waits may have begun to play.
            let goes_first = |pid: &u32| program_of(&root, *pid).is_some_and(|unit| first.contains(&unit));
            changes.stop_waiting(uses.0.keys().copied().filter(goes_first));
        } else if was_waiting && !disk.now {
            println!("The disk is calm");
            changes.nobody_waits()?;
            uses = Disk::default();
        }
    }
}

/// Keeps others off the cores the program in use runs on. `few` says that it needs no more
/// than the fast ones.
fn separate(changes: &mut Changes, front: &Front, cores: &Cores, few: bool, apart: &mut bool) -> Result<()> {
    if front.units.is_empty() {
        return Ok(());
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

/// Processor time used by everything since startup, in ticks.
fn total_time() -> Result<u64> {
    let stat = fs::read_to_string("/proc/stat").context("reading /proc/stat")?;
    let busy = stat.lines().next().and_then(|l| cores::busy_of(l.strip_prefix("cpu")?));
    Ok(busy.context("unexpected contents in /proc/stat")?.0)
}

/// The program in use, with everything it started. A terminal's shells can be programs of
/// their own, and a build running there is what you are watching.
#[derive(Default)]
struct Front {
    window: Option<u32>,
    /// None as well if there is no telling whose window it is.
    pid: Option<u32>,
    family: BTreeSet<u32>,
    units: BTreeSet<String>,
    time: u64,
    looks: u32,
}

impl Front {
    fn new(root: &Path, window: Option<u32>) -> Front {
        // Stands in for every X11 program, and there is no telling which one is in use.
        let known = window.filter(|pid| {
            !fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.starts_with("xwayland"))
        });
        let mut front = Front { window, pid: known, ..Front::default() };
        front.look();
        front.find_units(root);
        front
    }

    /// Finds the family again, and gives the processor time it used since the last look.
    /// What a child used counts for its parent once it ends, so nothing is lost.
    fn look(&mut self) -> u64 {
        self.looks = 0;
        let Some(pid) = self.pid else { return 0 };
        let all = processes();
        self.family = family(&all, pid);
        let time: u64 = self.family.iter().filter_map(|pid| all.get(pid)).map(|p| p.time).sum();
        time.saturating_sub(std::mem::replace(&mut self.time, time))
    }

    fn find_units(&mut self, root: &Path) {
        self.units = self.family.iter().filter_map(|pid| program_of(root, *pid)).collect();
    }
}

struct Process {
    parent: u32,
    /// Used by it and by the children it has seen end, in ticks.
    time: u64,
}

fn processes() -> HashMap<u32, Process> {
    let mut all = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else { continue };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
        // The name comes in brackets and may hold anything, so count from its end.
        let Some((_, rest)) = stat.rsplit_once(')') else { continue };
        let words: Vec<&str> = rest.split_whitespace().collect();
        let Some(parent) = words.get(1).and_then(|p| p.parse().ok()) else { continue };
        let time = words.iter().skip(11).take(4).filter_map(|t| t.parse::<u64>().ok()).sum();
        all.insert(pid, Process { parent, time });
    }
    all
}

/// A process and everything it started that is still running.
fn family(all: &HashMap<u32, Process>, pid: u32) -> BTreeSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (child, process) in all {
        children.entry(process.parent).or_default().push(*child);
    }
    let (mut todo, mut found) = (vec![pid], BTreeSet::new());
    while let Some(pid) = todo.pop() {
        if found.insert(pid) {
            todo.extend(children.remove(&pid).unwrap_or_default());
        }
    }
    found
}

/// Which program in the slice a process belongs to.
fn program_of(root: &Path, pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = Path::new("/sys/fs/cgroup").join(text.trim().strip_prefix("0::/")?);
    let first = path.strip_prefix(root).ok()?.components().next()?;
    first.as_os_str().to_str().map(String::from)
}

/// Programs playing or recording sound.
struct Sound {
    root: PathBuf,
    programs: BTreeSet<String>,
    asked: Option<Instant>,
}

impl Sound {
    /// Asks PipeWire, though not every time: it takes some work to answer.
    fn programs(&mut self) -> &BTreeSet<String> {
        if self.asked.is_none_or(|t| t.elapsed() > Duration::from_secs(4)) {
            self.asked = Some(Instant::now());
            let out = Command::new("pw-dump").stderr(Stdio::null()).output();
            let all: Vec<Value> =
                out.ok().and_then(|o| serde_json::from_slice(&o.stdout).ok()).unwrap_or_default();
            self.programs =
                sound_processes(&all).into_iter().filter_map(|pid| program_of(&self.root, pid)).collect();
        }
        &self.programs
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
        let all = [(1, 0), (5, 1), (6, 5), (7, 6), (8, 1)]
            .map(|(pid, parent)| (pid, Process { parent, time: 0 }))
            .into();
        assert_eq!(family(&all, 5), BTreeSet::from([5, 6, 7]));
        assert_eq!(family(&all, 99), BTreeSet::from([99]));
    }

    #[test]
    fn notes_survive_and_vanish_when_empty() {
        let dir = std::env::temp_dir().join(format!("whittle-focus-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut c = Changes::load(Some(&dir)).unwrap();
        c.shares.insert("a.scope".into(), "300".into());
        c.mark = Some(u64::MAX);
        c.save().unwrap();
        let mut again = Changes::load(Some(&dir)).unwrap();
        assert_eq!((again.shares["a.scope"].as_str(), again.mark, again.placed.len()), ("300", Some(u64::MAX), 0));
        (again.shares, again.mark) = (BTreeMap::new(), None);
        again.save().unwrap();
        assert!(!dir.join("whittle-focus.json").exists());
        fs::remove_dir_all(&dir).unwrap();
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
