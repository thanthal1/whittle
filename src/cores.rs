//! What each core of the processor is like: how fast it is rated, how fast it proves to be,
//! how often heat slows it, and how much it is given to do.
//!
//! The rating misses things. Cores rated the same can differ, and one in the middle of the
//! chip can run hotter than its neighbours. So each core is timed once a day, and the time
//! it spent slowed by heat is added up.

use crate::history::History;
use anyhow::{ensure, Result};
use std::collections::BTreeMap;
use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::time::{Duration, Instant};

/// A core at this much of the fastest one's speed still counts as fast. Slow cores on mixed
/// processors are rated at 60 to 75%, while equals differ by a few percent.
const FAST: f64 = 0.85;
/// How much faster than other fast cores one must prove to be, to be worth pointing out.
/// Repeated timings of one core differ by about half of this.
const GOLDEN: f64 = 1.03;

#[derive(Debug, Clone, PartialEq)]
pub struct Core {
    /// The processors that the kernel sees in it: two, if it runs two threads.
    pub cpus: Vec<usize>,
    /// The highest rated frequency in kHz, or 0 if unknown.
    pub rated: u64,
    /// Time slowed by its own heat since boot, in milliseconds.
    pub heat: u64,
}

impl Core {
    /// Cores go by the first processor in them.
    pub fn id(&self) -> usize {
        self.cpus[0]
    }
}

pub fn read(root: &Path) -> Vec<Core> {
    let mut cores: BTreeMap<String, Core> = BTreeMap::new();
    let folder = root.join("sys/devices/system/cpu");
    let mut ids: Vec<usize> = fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("cpu")?.parse().ok())
        .collect();
    ids.sort();
    for id in ids {
        let read = |file| fs::read_to_string(folder.join(format!("cpu{id}/{file}")));
        let number = |file| read(file).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        // One that is switched off has no such file.
        let Ok(siblings) = read("topology/thread_siblings_list") else { continue };
        cores
            .entry(siblings)
            .or_insert_with(|| Core {
                cpus: vec![],
                rated: number("cpufreq/cpuinfo_max_freq"),
                heat: number("thermal_throttle/core_throttle_total_time_ms"),
            })
            .cpus
            .push(id);
    }
    let mut cores: Vec<Core> = cores.into_values().collect();
    cores.sort_by_key(Core::id);
    cores
}

/// How fast each is, with the fastest as 1. What was measured counts over the rating.
fn speeds(cores: &[Core], measured: &BTreeMap<usize, f64>) -> Vec<f64> {
    let known: Option<Vec<f64>> = cores.iter().map(|c| measured.get(&c.id()).copied()).collect();
    let speeds = known.unwrap_or_else(|| cores.iter().map(|c| c.rated as f64).collect());
    let best = speeds.iter().copied().fold(0.0, f64::max);
    speeds.into_iter().map(|s| if best > 0.0 { s / best } else { 1.0 }).collect()
}

/// The processors on fast cores. All of them, where every core is alike.
pub fn fast(cores: &[Core], measured: &BTreeMap<usize, f64>) -> Vec<usize> {
    let mut cpus: Vec<usize> = cores
        .iter()
        .zip(speeds(cores, measured))
        .filter(|(_, speed)| *speed >= FAST)
        .flat_map(|(core, _)| core.cpus.clone())
        .collect();
    cpus.sort();
    cpus
}

/// Fast cores that proved to be faster than most of the others like them.
fn golden(cores: &[Core], measured: &BTreeMap<usize, f64>) -> Vec<usize> {
    let mut fast: Vec<(usize, f64)> =
        cores.iter().map(Core::id).zip(speeds(cores, measured)).filter(|(_, s)| *s >= FAST).collect();
    fast.sort_by(|a, b| a.1.total_cmp(&b.1));
    let Some((_, middle)) = fast.get(fast.len().saturating_sub(1) / 2).copied() else { return vec![] };
    let mut found: Vec<usize> = fast.iter().filter(|(_, s)| *s >= middle * GOLDEN).map(|(id, _)| *id).collect();
    found.sort();
    found
}

/// Times the same work on every core in turns, and gives each one's speed with the fastest
/// as 1. Keeps one core at a time busy, for about half a second each.
pub fn measure(cores: &[Core]) -> Result<BTreeMap<usize, f64>> {
    const VISITS: usize = 3;
    const VISIT: Duration = Duration::from_millis(200);
    ensure!(!cores.is_empty(), "no cores found in /sys");
    let mut times: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
    // On a thread of its own, since the place it may run is changed.
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                for _ in 0..VISITS {
                    for core in cores {
                        place(0, &set(&[core.id()]))?;
                        let (start, mut took) = (Instant::now(), Vec::new());
                        while start.elapsed() < VISIT {
                            let before = own_time();
                            std::hint::black_box(crate::bench::workload::draw());
                            // The first ones find it still speeding up.
                            if start.elapsed() > VISIT / 3 {
                                took.push(own_time() - before);
                            }
                        }
                        // Not the middle one, which other programs on the same core slow down.
                        took.sort_by(f64::total_cmp);
                        times.entry(core.id()).or_default().extend(took.get(took.len() / 5));
                    }
                }
                Ok(())
            })
            .join()
            .expect("timing does not panic")
    })?;
    let middle = |mut times: Vec<f64>| {
        times.sort_by(f64::total_cmp);
        times.get(times.len() / 2).copied()
    };
    let times: BTreeMap<usize, f64> =
        times.into_iter().filter_map(|(id, times)| Some((id, middle(times)?))).collect();
    let best = times.values().copied().fold(f64::INFINITY, f64::min);
    Ok(times.into_iter().map(|(id, time)| (id, best / time)).collect())
}

/// Processor time this thread has used, in seconds.
pub fn own_time() -> f64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: fills in the struct given.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

pub fn set(cpus: &[usize]) -> libc::cpu_set_t {
    // SAFETY: all zeros is an empty set, and CPU_SET checks the number itself.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        cpus.iter().for_each(|cpu| libc::CPU_SET(*cpu, &mut set));
        set
    }
}

/// Where a thread may run. 0 is this one.
pub fn placement(thread: u32) -> Option<libc::cpu_set_t> {
    // SAFETY: the kernel fills in a set of the size given.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let failed = libc::sched_getaffinity(thread as _, size_of::<libc::cpu_set_t>(), &mut set);
        (failed == 0).then_some(set)
    }
}

pub fn place(thread: u32, to: &libc::cpu_set_t) -> std::io::Result<()> {
    // SAFETY: reads a set of the size given.
    match unsafe { libc::sched_setaffinity(thread as _, size_of::<libc::cpu_set_t>(), to) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub fn show(root: &Path, history: &History) {
    let cores = read(root);
    let measured = history.core_speeds();
    let heat = history.core_heat();
    let work = Work::read(root);
    let rated = |khz| if khz > 0 { format!("{:.1} GHz", khz as f64 / 1e6) } else { "-".into() };
    say!("  core  threads     rated   speed   slowed by heat    busy   interrupts/s");
    for core in &cores {
        let threads: Vec<String> = core.cpus.iter().map(usize::to_string).collect();
        let sum = |all: &BTreeMap<usize, f64>| core.cpus.iter().filter_map(|c| all.get(c)).sum::<f64>();
        say!(
            "{:>6}  {:<7}{:>10}{:>8}{:>17}{:>8}{:>15}",
            core.id(),
            threads.join("+"),
            rated(core.rated),
            measured.get(&core.id()).map_or("-".into(), |s| format!("{:.0}%", s * 100.0)),
            format!("{:.1} s", heat.get(&core.id()).copied().unwrap_or(0).max(core.heat) as f64 / 1e3),
            format!("{:.0}%", sum(&work.busy) / core.cpus.len() as f64 * 100.0),
            format!("{:.0}", sum(&work.interrupts))
        );
    }
    say!("\nSpeed is measured, against the fastest. Busy and interrupts are since startup.");

    if measured.is_empty() {
        say!("Not timed yet. `whittle cores --measure` does it now, in under half a minute.");
        return;
    }
    let names = |ids: &[usize]| ids.iter().map(usize::to_string).collect::<Vec<_>>().join(", ");
    match golden(&cores, &measured)[..] {
        [] => say!("No golden cores: none is clearly faster than the others like it."),
        ref some => say!("Golden: {}, faster than the others like it.", names(some)),
    }
    let times = history.days.values().filter(|d| d.cores.values().any(|c| c.speed.is_some())).count();
    if times < 5 {
        say!("Timed on {times} day{} so far. After a week this is more certain.", if times == 1 { "" } else { "s" });
    }
}

/// What each processor was given to do since startup.
struct Work {
    busy: BTreeMap<usize, f64>,
    /// From devices, a second.
    interrupts: BTreeMap<usize, f64>,
}

impl Work {
    fn read(root: &Path) -> Work {
        let read = |path| fs::read_to_string(root.join(path)).unwrap_or_default();
        let uptime: f64 =
            read("proc/uptime").split_whitespace().next().and_then(|t| t.parse().ok()).unwrap_or(0.0);
        let busy = read("proc/stat")
            .lines()
            .filter_map(|line| {
                let (name, numbers) = line.split_once(' ')?;
                let (busy, all) = busy_of(numbers)?;
                Some((name.strip_prefix("cpu")?.parse().ok()?, busy as f64 / all.max(1) as f64))
            })
            .collect();
        Work { busy, interrupts: interrupts(&read("proc/interrupts"), uptime.max(1.0)) }
    }
}

/// The busy part and all of the time in a line of /proc/stat, without its name.
pub fn busy_of(numbers: &str) -> Option<(u64, u64)> {
    // user nice system idle iowait irq softirq steal. Guests are in user already.
    let times: Vec<u64> = numbers.split_whitespace().take(8).map_while(|n| n.parse().ok()).collect();
    let all: u64 = times.iter().sum();
    Some((all - times.get(3)? - times.get(4)?, all))
}

fn interrupts(text: &str, seconds: f64) -> BTreeMap<usize, f64> {
    let mut lines = text.lines();
    let cpus: Vec<usize> =
        lines.next().unwrap_or("").split_whitespace().filter_map(|c| c.strip_prefix("CPU")?.parse().ok()).collect();
    let mut sums = BTreeMap::new();
    for line in lines {
        let mut words = line.split_whitespace();
        // Those with a name instead of a number are the kernel's own, such as its timer.
        if !words.next().is_some_and(|w| w.trim_end_matches(':').parse::<u32>().is_ok()) {
            continue;
        }
        for (cpu, count) in cpus.iter().zip(words) {
            *sums.entry(*cpu).or_insert(0.0) += count.parse::<f64>().unwrap_or(0.0) / seconds;
        }
    }
    sums
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Like an i7-1260P: four fast cores of two threads, then eight slow ones.
    fn mixed() -> Vec<Core> {
        let fast = (0..4).map(|n| Core { cpus: vec![n * 2, n * 2 + 1], rated: 4_700_000, heat: 0 });
        fast.chain((8..16).map(|n| Core { cpus: vec![n], rated: 3_400_000, heat: 0 })).collect()
    }

    #[test]
    fn tells_fast_cores_from_slow_ones() {
        let none = BTreeMap::new();
        assert_eq!(fast(&mixed(), &none), [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(fast(&mixed()[4..], &none), [8, 9, 10, 11, 12, 13, 14, 15], "all alike");
        let unrated = [Core { cpus: vec![0], rated: 0, heat: 0 }, Core { cpus: vec![1], rated: 0, heat: 0 }];
        assert_eq!(fast(&unrated, &none), [0, 1]);
    }

    #[test]
    fn measured_speed_counts_over_the_rating() {
        let cores = &mixed()[..4];
        let measured = BTreeMap::from([(0, 1.0), (2, 0.99), (4, 0.7), (6, 0.98)]);
        assert_eq!(fast(cores, &measured), [0, 1, 2, 3, 6, 7]);
        // Not while some are missing.
        assert_eq!(fast(cores, &BTreeMap::from([(4, 0.7)])).len(), 8);
    }

    #[test]
    fn golden_cores_stand_out() {
        let cores = &mixed()[..4];
        assert_eq!(golden(cores, &BTreeMap::from([(0, 0.99), (2, 1.0), (4, 0.995), (6, 0.98)])), [0usize; 0]);
        assert_eq!(golden(cores, &BTreeMap::from([(0, 0.95), (2, 1.0), (4, 0.94), (6, 0.95)])), [2]);
    }

    #[test]
    fn reads_the_kernels_counts() {
        assert_eq!(busy_of(" 10 1 5 80 4 1 1 0 9 9"), Some((18, 102)));
        let text = "     CPU0  CPU2\n  9:  100  40  IO-APIC acpi\nLOC: 9999 9999 timer\n 14: 0 60 gpio\n";
        assert_eq!(interrupts(text, 10.0), BTreeMap::from([(0, 10.0), (2, 10.0)]));
    }
}
