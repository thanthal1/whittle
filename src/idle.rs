//! While memory gets short, puts away what programs hold that you left some time ago, before
//! something needs the room. The kernel would do the same, but only once a program asks for
//! memory, which then waits for it.
//!
//! Only where all swap is zram. From there memory is back in a moment. From a disk, or from
//! zswap where that hands on to one, coming back took five times longer than what the kernel
//! had chosen by itself (`tests/vm/idle.sh`).
//!
//! It needs no root, and there is nothing to undo: a program takes back what it uses.

use crate::focus::{name_of, readable};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;
/// How often to see whether memory is short.
const EVERY: Duration = Duration::from_secs(10);
/// How much at a time. Little enough that one you turn to is soon left alone.
const STEP: u64 = 8 * MIB;
/// Not worth the trouble below this.
const SMALL: u64 = 32 * MIB;

/// When each program was last in use, by its unit. Only those that were, since this began.
#[derive(Clone, Default)]
pub struct Left(Arc<Mutex<HashMap<String, Instant>>>);

impl Left {
    /// These are in use now, and those no longer.
    pub fn turn(&self, from: impl IntoIterator<Item = String>, to: impl IntoIterator<Item = String>) {
        let mut left = self.lock();
        left.extend(from.into_iter().map(|unit| (unit, Instant::now())));
        for unit in to {
            left.remove(&unit);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Those left for this long, the longest first.
    fn since(&self, time: Duration) -> Vec<(String, Duration)> {
        let mut all: Vec<_> = self.lock().iter().map(|(unit, at)| (unit.clone(), at.elapsed())).collect();
        all.retain(|(_, ago)| *ago >= time);
        all.sort_by_key(|(_, ago)| std::cmp::Reverse(*ago));
        all
    }

    fn forget(&self, unit: &str) {
        self.lock().remove(unit);
    }

    fn has(&self, unit: &str) -> bool {
        self.lock().contains_key(unit)
    }
}

/// Starts doing so in the background, for programs left for this long.
pub fn start(root: PathBuf, after: Duration) -> Left {
    let left = Left::default();
    let theirs = left.clone();
    std::thread::spawn(move || {
        // Only with processor time that nobody else wants.
        // SAFETY: all zeros is a valid one (musl's has more in it than a priority), and
        // the call changes this thread alone.
        unsafe {
            let param: libc::sched_param = std::mem::zeroed();
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
        }
        let mut idle = Idle { root, after, left: theirs, taken: HashMap::new(), alone: HashSet::new() };
        loop {
            std::thread::sleep(EVERY.min(idle.after.max(Duration::from_secs(1))));
            if let Err(e) = idle.step() {
                println!("Going on without putting idle memory away: {e:#}");
                return;
            }
        }
    });
    left
}

/// What was taken from a program, and how much it had taken back before.
struct Taken {
    bytes: u64,
    back: u64,
}

struct Idle {
    root: PathBuf,
    after: Duration,
    left: Left,
    taken: HashMap<String, Taken>,
    /// Those with nothing more to give, or that want it back, until they are in use again.
    alone: HashSet<String>,
}

impl Idle {
    fn step(&mut self) -> Result<()> {
        self.taken.retain(|unit, _| self.left.has(unit));
        self.alone.retain(|unit| self.left.has(unit));
        if !short(&fs::read_to_string("/proc/meminfo")?) || !all_zram(&fs::read_to_string("/proc/swaps")?) {
            return Ok(());
        }
        for (unit, ago) in self.left.since(self.after) {
            let folder = self.root.join(&unit);
            let Some(held) = Held::of(&folder) else {
                self.left.forget(&unit);
                continue;
            };
            let taken = self.taken.remove(&unit).unwrap_or(Taken { bytes: 0, back: held.back });
            if works_on(&taken, held.back) {
                println!("{} still uses its memory, so it keeps that", name_in(&folder, &unit));
                self.alone.insert(unit);
                continue;
            }
            let (bytes, back) = (taken.bytes, taken.back);
            self.taken.insert(unit.clone(), taken);
            if self.alone.contains(&unit) || held.memory < SMALL {
                continue;
            }
            // The kernel takes what was used longest ago first, so the last part is what it
            // is most likely to want first.
            let most = ((bytes + held.memory) / 4 * 3).saturating_sub(bytes);
            let (enough, more) = self.take(&unit, &folder, most)?;
            if more > 0 {
                let minutes = ago.as_secs() / 60;
                let name = name_in(&folder, &unit);
                println!("Memory is short: put away {} MiB of {name}, left {minutes} min ago", more / MIB);
                self.taken.insert(unit.clone(), Taken { bytes: bytes + more, back });
            }
            if enough {
                return Ok(());
            }
            self.alone.insert(unit);
        }
        Ok(())
    }

    /// Takes up to this much. Says whether there is room enough now, and how much it took.
    fn take(&self, unit: &str, folder: &Path, most: u64) -> Result<(bool, u64)> {
        let mut taken = 0;
        while taken < most && self.left.has(unit) {
            let begun = Instant::now();
            let request = format!("{STEP} swappiness=max");
            match fs::write(folder.join("memory.reclaim"), request) {
                Ok(()) => taken += STEP,
                // It has no more to give.
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => return Ok((false, taken)),
                // It has ended.
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV)) => return Ok((false, 0)),
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                    anyhow::bail!("this kernel can't be asked for idle memory alone")
                }
                Err(e) => return Err(e.into()),
            }
            if !short(&fs::read_to_string("/proc/meminfo")?) {
                return Ok((true, taken));
            }
            // A quarter of one core at most.
            std::thread::sleep(begun.elapsed() * 3);
        }
        // Turned to meanwhile, which is no reason to go on with another.
        Ok((!self.left.has(unit), taken))
    }
}

/// What the first process in a unit is called, or else the unit.
fn name_in(folder: &Path, unit: &str) -> String {
    let first = fs::read_to_string(folder.join("cgroup.procs")).ok().and_then(|all| all.lines().next()?.parse().ok());
    first.map(name_of).filter(|name| !name.is_empty()).unwrap_or_else(|| readable(unit))
}

/// Whether a program took back so much, for not being in use, that it must be working.
fn works_on(taken: &Taken, back: u64) -> bool {
    taken.bytes > 0 && back.saturating_sub(taken.back) > taken.bytes / 4
}

struct Held {
    /// Its own memory, not files.
    memory: u64,
    /// All it ever took back from swap.
    back: u64,
}

impl Held {
    fn of(folder: &Path) -> Option<Held> {
        Held::from(&fs::read_to_string(folder.join("memory.stat")).ok()?)
    }

    fn from(stat: &str) -> Option<Held> {
        let of = |name: &str| stat.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse::<u64>().ok());
        // SAFETY: only asks for a number.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        Some(Held { memory: of("anon")?, back: of("workingset_refault_anon")? * page })
    }
}

/// Whether less than a third of memory can still be had, or than 2 GiB on larger machines, and
/// swap has room. A program being opened rarely takes more.
fn short(meminfo: &str) -> bool {
    let of = |name: &str| {
        let line = meminfo.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':'));
        line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0)
    };
    let room = of("SwapFree") > of("SwapTotal") / 4;
    room && of("MemAvailable") < (of("MemTotal") / 3).min(2 << 20)
}

fn all_zram(swaps: &str) -> bool {
    let mut names = swaps.lines().skip(1).filter_map(|l| l.split_whitespace().next()).peekable();
    names.peek().is_some() && names.all(|name| name.starts_with("/dev/zram"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_memory_is_short() {
        let info = |total: u64, available: u64, swap: u64| {
            format!("MemTotal: {total} kB\nMemAvailable: {available} kB\nSwapTotal: 1000 kB\nSwapFree: {swap} kB\n")
        };
        assert!(short(&info(3_000_000, 900_000, 1000)));
        assert!(!short(&info(3_000_000, 1_100_000, 1000)));
        // Swap is nearly full, so there is nowhere to put it.
        assert!(!short(&info(3_000_000, 900_000, 200)));
        // A third would be far more than anything needs.
        assert!(!short(&info(48_000_000, 3_000_000, 1000)));
        assert!(!short("MemTotal: 3000000 kB\nMemAvailable: 1 kB\n"), "no swap at all");
    }

    #[test]
    fn only_where_all_swap_is_zram() {
        let head = "Filename Type Size Used Priority\n";
        assert!(all_zram(&format!("{head}/dev/zram0 partition 1 0 100\n")));
        assert!(!all_zram(&format!("{head}/dev/zram0 partition 1 0 100\n/swapfile file 1 0 -2\n")));
        assert!(!all_zram(head));
    }

    #[test]
    fn the_longest_left_goes_first_and_the_one_in_use_never() {
        let left = Left::default();
        left.turn(["a".to_string()], []);
        std::thread::sleep(Duration::from_millis(5));
        left.turn(["b".to_string()], ["c".to_string()]);
        let names = |l: &Left| l.since(Duration::ZERO).into_iter().map(|(unit, _)| unit).collect::<Vec<_>>();
        assert_eq!(names(&left), ["a", "b"]);
        left.turn(["c".to_string()], ["a".to_string()]);
        assert_eq!(names(&left), ["b", "c"]);
        assert!(left.since(Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn sees_one_that_works_on() {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        let held = Held::from("anon 5000\nanon_thp 1\nworkingset_refault_anon 10\nworkingset_refault_file 99\n").unwrap();
        assert_eq!((held.memory, held.back), (5000, 10 * page));
        let taken = Taken { bytes: 100 * MIB, back: 10 * MIB };
        assert!(!works_on(&taken, 30 * MIB));
        assert!(works_on(&taken, 40 * MIB));
    }
}
