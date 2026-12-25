//! Compares two setups by running the same small jobs under each, in turns.

pub mod stats;
pub mod workload;

use crate::{quiet, sample};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use stats::{Change, Verdict};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use workload::Workload;

const MIB: usize = 1 << 20;
/// What the memory test may hold when it is boxed in: enough to be realistic, small
/// enough that the rest of the machine never notices.
const BOX: usize = 256 * MIB;

#[derive(Subcommand)]
pub enum Bench {
    /// Compare a setup with itself, to see how small a change this machine can show
    Check {
        #[command(flatten)]
        options: Options,
    },
    /// Switch between two setups, measuring each in turn
    Ab {
        /// Command that puts the current setup in place. Also run at the end, whatever happens
        #[arg(long, value_name = "COMMAND")]
        a: String,
        /// Command that puts the setup to try in place
        #[arg(long, value_name = "COMMAND")]
        b: String,
        #[command(flatten)]
        options: Options,
    },
    /// Measure the setup that is running and save it under a name, for `compare`
    Run {
        /// Name for this setup, such as "stock"
        #[arg(long = "as", value_name = "NAME")]
        label: String,
        #[command(flatten)]
        options: Options,
    },
    /// Compare two saved setups, such as two kernels. Each needs runs from two boots or more
    Compare {
        a: String,
        b: String,
        #[command(flatten)]
        judge: Judge,
    },
    /// Run one job and print its number
    #[command(hide = true)]
    Worker { workload: Workload, #[arg(long, default_value_t = BOX)] memory: usize },
    /// Act like a program drawing 60 frames a second, for as long as another one runs
    #[command(hide = true)]
    Frames {
        beside: u32,
        /// Let nothing else use the other half of its core meanwhile
        #[arg(long)]
        alone: bool,
    },
    /// Act like a program used now and then, with this many MiB of memory and this file
    #[command(hide = true)]
    Used { seconds: u64, memory: usize, file: PathBuf },
    /// Go round in this many MiB of memory until stopped
    #[command(hide = true)]
    Fill { memory: usize, progress: PathBuf },
    /// Act like a program that is left alone with this many MiB, until the file `wake` is there
    #[command(hide = true)]
    Idle { memory: usize, wake: PathBuf },
    /// How slow `whittle focus` would find the core this runs on, in milliseconds a frame
    #[command(hide = true)]
    FrameNow,
    /// Save a small file in this folder three times a second, until the file `end` is there
    #[command(hide = true)]
    Saves { dir: PathBuf, end: PathBuf },
    /// Act like a program being opened, which fills this many MiB and reads parts of this file
    #[command(hide = true)]
    Launch { memory: usize, file: PathBuf },
}

#[derive(Args)]
pub struct Options {
    /// Which jobs to run [default: all]
    #[arg(value_enum)]
    workloads: Vec<Workload>,
    /// How many times to measure each setup
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(2..))]
    rounds: u32,
    /// Let the memory test fill all of this machine's memory instead of a small box.
    /// More realistic, but everything else will crawl. Close your work first
    #[arg(long)]
    fill_ram: bool,
    #[command(flatten)]
    judge: Judge,
}

#[derive(Args, Clone, Copy)]
pub struct Judge {
    /// Ignore changes smaller than this many percent
    #[arg(long, default_value_t = 2.0, value_name = "PERCENT")]
    min: f64,
    /// Print results as JSON
    #[arg(long)]
    json: bool,
}

/// One saved measurement, a line in bench.jsonl.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    label: String,
    workload: Workload,
    seconds: f64,
    boot_id: String,
    kernel: String,
    time: u64,
}

#[derive(Serialize)]
struct Row {
    workload: Workload,
    a: f64,
    b: f64,
    change: Change,
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// The typical one, what 95% stay under, and the worst, in milliseconds.
fn say_spread(mut took: Vec<f64>) -> Result<()> {
    ensure!(!took.is_empty(), "no time to do anything");
    took.sort_by(f64::total_cmp);
    let at = |percent| took[(took.len() - 1) * percent / 100] * 1e3;
    say!("{:.1} {:.1} {:.1}", at(50), at(95), at(100));
    Ok(())
}

pub fn run(command: Bench, state: &Path) -> Result<()> {
    fs::create_dir_all(state).with_context(|| format!("creating {}", state.display()))?;
    match command {
        Bench::Worker { workload, memory } => {
            say!("{:e}", workload.run(state, memory)?);
            Ok(())
        }
        Bench::Used { seconds, memory, file } => {
            say_spread(workload::be_used(seconds, memory * MIB, &file)?)
        }
        Bench::FrameNow => {
            say!("{:.1}", workload::frame_now() * 1e3);
            Ok(())
        }
        Bench::Saves { dir, end } => say_spread(workload::saves(&dir, &end)?),
        Bench::Idle { memory, wake } => {
            say!("{:.1}", workload::be_idle(memory * MIB, &wake)? * 1e3);
            Ok(())
        }
        Bench::Launch { memory, file } => {
            say!("{:.1}", workload::be_opened(memory * MIB, &file)? * 1e3);
            Ok(())
        }
        Bench::Fill { memory, progress } => workload::fill_memory(memory * MIB, &progress),
        Bench::Frames { beside, alone } => {
            if alone {
                // SAFETY: only asks for a mark on this process.
                let failed = unsafe { libc::prctl(libc::PR_SCHED_CORE, libc::PR_SCHED_CORE_CREATE, 0, 1, 0) };
                ensure!(failed == 0, "core scheduling: {}", std::io::Error::last_os_error());
            }
            let frames = workload::frames(|| Path::new("/proc").join(beside.to_string()).exists());
            ensure!(!frames.is_empty(), "process {beside} is not running");
            let mut took: Vec<f64> = frames.iter().map(|(_, took)| *took).collect();
            took.sort_by(f64::total_cmp);
            let at = |percent| took[(took.len() - 1) * percent / 100] * 1e3;
            // Something that watches first needs a moment to act, so count without that too.
            let late = |after: f64| {
                let counted: Vec<_> = frames.iter().filter(|(due, _)| *due >= after).collect();
                let late = counted.iter().filter(|(_, took)| *took > workload::FRAME.as_secs_f64()).count();
                late as f64 * 100.0 / counted.len().max(1) as f64
            };
            say!("{:.1} {:.1} {:.1} {:.1}", at(50), at(95), late(0.0), late(3.0));
            Ok(())
        }
        Bench::Check { options } => {
            let rows = take_turns(None, &options, state)?;
            show(&rows, "first", "second", options.judge)?;
            if !options.judge.json {
                say!("\nBoth sides were the same setup, so any \"better\" or \"worse\" is a false alarm.");
                say!("The ranges show how large a change must be to stand out here.");
            }
            Ok(())
        }
        Bench::Ab { a, b, options } => {
            let rows = take_turns(Some((&a, &b)), &options, state)?;
            show(&rows, "A", "B", options.judge)
        }
        Bench::Run { label, options } => {
            let (list, memory) = prepare(&options)?;
            let mut file =
                OpenOptions::new().create(true).append(true).open(state.join("bench.jsonl"))?;
            let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().to_string();
            let kernel = sample::release(Path::new("/"))?;
            for round in 0..=options.rounds {
                for &workload in &list {
                    let seconds = measure(workload, memory, state)?;
                    if round == 0 {
                        continue; // Warming up.
                    }
                    let saved = Saved {
                        label: label.clone(),
                        workload,
                        seconds,
                        boot_id: boot_id.clone(),
                        kernel: kernel.clone(),
                        time: sample::now()?,
                    };
                    writeln!(file, "{}", serde_json::to_string(&saved)?)?;
                }
                progress(round, options.rounds);
            }
            say!("Saved {} rounds as \"{label}\".", options.rounds);
            Ok(())
        }
        Bench::Compare { a, b, judge } => {
            let rows = compare(&load(state)?, &a, &b, judge)?;
            show(&rows, &a, &b, judge)
        }
    }
}

/// Measure A and B in pairs, swapping which goes first each time.
fn take_turns(
    commands: Option<(&str, &str)>,
    options: &Options,
    state: &Path,
) -> Result<Vec<Row>> {
    let (list, memory) = prepare(options)?;
    let mut seconds: BTreeMap<Workload, [Vec<f64>; 2]> = BTreeMap::new();

    let outcome = (|| -> Result<()> {
        for round in 0..=options.rounds {
            let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
            for side in order {
                if let Some((a, b)) = commands {
                    shell([a, b][side])?;
                }
                for &workload in &list {
                    let took = measure(workload, memory, state)
                        .with_context(|| format!("in setup {}", ["A", "B"][side]))?;
                    // The first round only warms things up.
                    if round > 0 {
                        seconds.entry(workload).or_default()[side].push(took);
                    }
                }
            }
            progress(round, options.rounds);
        }
        Ok(())
    })();
    // Put A back even after a failure or Ctrl-C.
    if let Some((a, _)) = commands {
        shell(a).context("putting setup A back; check it by hand")?;
    }
    outcome?;

    let alpha = 0.05 / list.len() as f64;
    seconds
        .into_iter()
        .map(|(workload, [a, b])| {
            let change = stats::paired(&a, &b, alpha, options.judge.min / 100.0)
                .with_context(|| format!("{} gave unusable numbers", workload.name()))?;
            Ok(Row { workload, a: stats::median(&a), b: stats::median(&b), change })
        })
        .collect()
}

fn compare(saved: &[Saved], a: &str, b: &str, judge: Judge) -> Result<Vec<Row>> {
    // Boil each boot down to one number per workload.
    let per_boot = |label: &str| -> BTreeMap<Workload, Vec<f64>> {
        let mut boots: BTreeMap<(Workload, &str), Vec<f64>> = BTreeMap::new();
        for s in saved.iter().filter(|s| s.label == label) {
            boots.entry((s.workload, &s.boot_id)).or_default().push(s.seconds);
        }
        let mut out: BTreeMap<Workload, Vec<f64>> = BTreeMap::new();
        for ((workload, _), seconds) in boots {
            out.entry(workload).or_default().push(stats::median(&seconds));
        }
        out
    };
    let (of_a, of_b) = (per_boot(a), per_boot(b));
    for (label, found) in [(a, &of_a), (b, &of_b)] {
        ensure!(!found.is_empty(), "nothing saved as \"{label}\". Use `whittle bench run --as {label}`");
    }
    let shared: Vec<Workload> = of_a.keys().copied().filter(|w| of_b.contains_key(w)).collect();
    ensure!(!shared.is_empty(), "\"{a}\" and \"{b}\" have no jobs in common");
    let alpha = 0.05 / shared.len() as f64;
    shared
        .into_iter()
        .map(|w| {
            let change = stats::unpaired(&of_a[&w], &of_b[&w], alpha, judge.min / 100.0)
                .with_context(|| {
                    format!(
                        "{} needs two boots or more of each, and has {} and {}. \
                         Restart and run it again: one boot can be lucky",
                        w.name(),
                        of_a[&w].len(),
                        of_b[&w].len()
                    )
                })?;
            Ok(Row { workload: w, a: stats::median(&of_a[&w]), b: stats::median(&of_b[&w]), change })
        })
        .collect()
}

fn load(state: &Path) -> Result<Vec<Saved>> {
    let path = state.join("bench.jsonl");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    text.lines()
        .map(|l| serde_json::from_str(l).with_context(|| format!("reading {}", path.display())))
        .collect()
}

/// Sort out what to run, and point out anything that would spoil the numbers.
fn prepare(options: &Options) -> Result<(Vec<Workload>, Option<usize>)> {
    // SAFETY: the handler only sets an atomic flag.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(signal, stop as *const () as libc::sighandler_t);
        }
    }
    let mut list =
        if options.workloads.is_empty() { Workload::ALL.to_vec() } else { options.workloads.clone() };
    list.sort();
    list.dedup();

    let now = sample::Sample::take(Path::new("/"))?;
    let load: f64 = fs::read_to_string("/proc/loadavg")?
        .split(' ')
        .next()
        .and_then(|l| l.parse().ok())
        .unwrap_or(0.0);
    // The load is an average over the last minute, so just after freezing it is stale.
    let quiet = std::env::var_os(quiet::MARK).is_some();
    if !quiet && load > std::thread::available_parallelism()?.get() as f64 / 4.0 {
        eprintln!("Note: the machine is busy (load {load}). Close what you can for clearer results.");
    }
    if on_battery() {
        eprintln!("Note: running on battery, which can change speed partway. Plug in if you can.");
    }
    let memory = options.fill_ram.then_some(now.mem_available_kb as usize * 1024);
    Ok((list, memory))
}

fn on_battery() -> bool {
    let mut mains = fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| fs::read_to_string(d.path().join("online")).ok())
        .peekable();
    mains.peek().is_some() && mains.all(|online| online.trim() == "0")
}

/// Run one job in a process of its own. Unless told to fill all of memory, the
/// memory job goes in a small box, so it swaps while the rest of the machine doesn't.
fn measure(workload: Workload, fill: Option<usize>, state: &Path) -> Result<f64> {
    if STOP.load(Ordering::Relaxed) {
        bail!("stopped");
    }
    let me = std::env::current_exe()?;
    let mut command = match (workload, fill) {
        (Workload::Memory, None) => {
            let mut c = Command::new("systemd-run");
            // SAFETY: this cannot fail and touches no memory of ours.
            if unsafe { libc::geteuid() } != 0 {
                c.arg("--user");
            }
            if std::env::var_os(quiet::MARK).is_some() {
                c.arg(format!("--slice={}", quiet::SLICE));
            }
            c.args(["--scope", "--quiet", "--collect"])
                .arg(format!("--property=MemoryMax={BOX}"))
                .arg("--")
                .arg(me);
            c
        }
        _ => Command::new(me),
    };
    let out = command
        .arg("--state")
        .arg(state)
        .args(["bench", "worker", workload.name(), "--memory"])
        .arg(fill.unwrap_or(BOX).to_string())
        .output()
        .with_context(|| format!("starting the {} job", workload.name()))?;
    if STOP.load(Ordering::Relaxed) {
        bail!("stopped");
    }
    if out.status.signal() == Some(libc::SIGKILL) || out.status.code() == Some(128 + libc::SIGKILL) {
        let guard = fs::read_to_string("/sys/kernel/mm/lru_gen/min_ttl_ms").unwrap_or_default();
        let guard = guard.trim();
        bail!(
            "the {} job was killed because memory ran out. {}",
            workload.name(),
            if matches!(guard, "" | "0") {
                "Is there any swap?".to_string()
            } else {
                format!(
                    "Is there any swap? This kernel also kills programs rather than let them \
                     thrash (/sys/kernel/mm/lru_gen/min_ttl_ms is {guard})"
                )
            }
        );
    }
    ensure!(
        out.status.success(),
        "the {} job failed: {}",
        workload.name(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    String::from_utf8(out.stdout)?.trim().parse().context("the job printed no number")
}

fn shell(command: &str) -> Result<()> {
    let out = Command::new("sh").args(["-c", command]).output()?;
    ensure!(
        out.status.success(),
        "`{command}` failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

fn progress(round: u32, rounds: u32) {
    match round {
        0 => eprintln!("Warmed up. Measuring {rounds} rounds."),
        _ => eprintln!("  round {round} of {rounds}"),
    }
}

fn show(rows: &[Row], a: &str, b: &str, judge: Judge) -> Result<()> {
    if judge.json {
        say!("{}", serde_json::to_string_pretty(rows)?);
        return Ok(());
    }
    // Long names would push the columns apart.
    let short = |s: &str| s.chars().take(10).collect::<String>();
    say!("{:<10}{:>11}{:>11}{:>9}   {:<20}", "", short(a), short(b), "change", "likely range");
    for r in rows {
        let c = r.change;
        say!(
            "{:<10}{:>11}{:>11}{:>9}   {:<20}{}",
            r.workload.name(),
            time(r.a),
            time(r.b),
            percent(c.estimate),
            format!("{} to {}", percent(c.low), percent(c.high)),
            match c.verdict {
                Verdict::Better => format!("{} is better", short(b)),
                Verdict::Worse => format!("{} is worse", short(b)),
                Verdict::Same => format!("no change above {}%", judge.min),
                Verdict::Unclear => "unclear, try more rounds".into(),
            }
        );
    }
    Ok(())
}

fn percent(fraction: f64) -> String {
    format!("{:+.1}%", fraction * 100.0)
}

fn time(seconds: f64) -> String {
    match seconds {
        s if s < 1e-6 => format!("{:.0} ns", s * 1e9),
        s if s < 1e-3 => format!("{:.1} us", s * 1e6),
        s if s < 1.0 => format!("{:.2} ms", s * 1e3),
        s => format!("{s:.2} s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(label: &str, boot: &str, seconds: f64) -> Saved {
        Saved {
            label: label.into(),
            workload: Workload::Start,
            seconds,
            boot_id: boot.into(),
            kernel: "k".into(),
            time: 0,
        }
    }

    #[test]
    fn many_runs_of_one_boot_are_not_enough() {
        let judge = Judge { min: 2.0, json: false };
        let mut runs: Vec<Saved> = (0..50).map(|_| saved("old", "1", 1.0)).collect();
        runs.extend((0..50).map(|_| saved("new", "2", 0.5)));
        let error = compare(&runs, "old", "new", judge).err().unwrap().to_string();
        assert!(error.contains("has 1 and 1"), "{error}");

        for (boot, wobble) in [("3", 1.01), ("4", 0.99)] {
            runs.push(saved("old", boot, wobble));
            runs.push(saved("new", &format!("{boot}b"), 0.5 * wobble));
        }
        let rows = compare(&runs, "old", "new", judge).unwrap();
        assert_eq!(rows[0].change.verdict, Verdict::Better);
    }
}
