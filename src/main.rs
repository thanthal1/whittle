//! whittle learns how a machine uses its kernel, then fits the kernel to it.
//! It records and advises, and changes nothing unless told to with `quiet`, `focus` or `harden`.

/// Print a line, and stop quietly if the reader has gone, as with `| head`.
macro_rules! say {
    ($($t:tt)*) => {
        if std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{}\n", format_args!($($t)*))).is_err() { std::process::exit(0) }
    };
}

mod battery;
mod bench;
mod catalog;
mod config;
mod cores;
mod desktop;
mod focus;
mod harden;
mod history;
mod idle;
mod plan;
mod quiet;
mod sample;
mod tune;

use anyhow::{bail, Context, Result};
use catalog::{normalize, Catalog};
use clap::{Parser, Subcommand};
use config::{Config, Level};
use history::{History, DAY};
use plan::{Keep, Plan, Reach};
use sample::Sample;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Learns how this machine uses its kernel, then fits the kernel to it.\n\nIt records and advises, and changes nothing unless told to with quiet, focus or harden.")]
struct Cli {
    /// Where to keep what was learned [default: ~/.local/state/whittle]
    #[arg(long, global = true, value_name = "DIR")]
    state: Option<PathBuf>,
    /// Config file [default: ~/.config/whittle/config.toml]
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Plan for this installed kernel instead of the running one
    #[arg(long, global = true, value_name = "RELEASE")]
    kernel: Option<String>,
    /// Read /proc, /sys and modules from below this directory
    #[arg(long, global = true, hide = true, default_value = "/")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Note what is in use right now
    Record,
    /// Show what has been learned and how the machine is coping
    Status,
    /// Show which modules could be blocked
    Plan {
        /// Name every module that could be blocked
        #[arg(long)]
        list: bool,
        /// Print the whole plan as JSON, with a reason for each module
        #[arg(long)]
        json: bool,
    },
    /// Explain what would happen to one module
    Why { module: String },
    /// Check what blocking would have broken, had it started earlier
    Backtest {
        /// Pretend blocking started after this many recorded days
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
        after: u32,
    },
    /// Show how fast each core is, how often heat slows it, and what it does
    Cores {
        /// Time each core now, instead of once a day while recording
        #[arg(long)]
        measure: bool,
    },
    /// Suggest processor, memory and swap settings to try, with reasons
    Tune {
        /// Print what was found and suggested as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show what drains the battery, and measure whether power settings help
    Battery {
        #[command(subcommand)]
        command: Option<battery::Battery>,
    },
    /// Measure whether a change helps, or is just noise
    Bench {
        #[command(subcommand)]
        command: bench::Bench,
    },
    /// Freeze everything else for a while, to measure without interference
    ///
    /// Switches to a text screen, freezes the desktop, programs, containers and virtual
    /// machines, and holds the CPU at a steady speed. Everything carries on where it was
    /// when the command ends. Network connections may drop meanwhile.
    Quiet(quiet::Quiet),
    /// Keep the program you are using smooth while others work
    ///
    /// The program you are using gets most of the processor when it asks for it, on fast
    /// cores that it shares with nothing else. Others get all that it leaves.
    Focus {
        #[command(subcommand)]
        command: focus::Focus,
    },
    /// Refuse to load kernel modules this machine never needed, for security
    ///
    /// Off unless the config has a `harden` setting. It does not make the machine faster.
    Harden {
        #[command(subcommand)]
        command: harden::Harden,
    },
    #[command(hide = true)]
    QuietInside {
        console: u16,
        #[arg(long)]
        shell: bool,
        #[arg(last = true)]
        command: Vec<String>,
    },
    #[command(hide = true)]
    QuietConsole { console: u16 },
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("whittle: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Quiet(options) => return quiet::run(options),
        Command::QuietInside { console, shell, command } => {
            std::process::exit(quiet::inside(console, shell, &command)?)
        }
        Command::QuietConsole { console } => return quiet::show_console(console),
        _ => {}
    }
    let state = match &cli.state {
        Some(dir) => dir.clone(),
        None => user_dir("XDG_STATE_HOME", ".local/state")?.join("whittle"),
    };
    let config = || match &cli.config {
        Some(path) => Config::load(path, true),
        None => Config::load(&user_dir("XDG_CONFIG_HOME", ".config")?.join("whittle/config.toml"), false),
    };
    if let Command::Focus { command } = cli.command {
        let config = config()?;
        return focus::run(command, cli.state.as_deref(), &state, config.put_away_after, config.own_core);
    }
    if let Command::Battery { command } = cli.command {
        return battery::run(command, &cli.root);
    }
    if let Command::Bench { command } = cli.command {
        return bench::run(command, &state);
    }
    if let Command::Tune { json } = cli.command {
        let machine = tune::Machine::read(&cli.root)?;
        if json {
            let all = serde_json::json!({ "machine": machine, "suggestions": machine.suggest() });
            say!("{}", serde_json::to_string_pretty(&all)?);
        } else {
            tune::show(&machine, &History::load(&state)?);
        }
        return Ok(());
    }
    if let Command::Record = cli.command {
        let sample = Sample::take(&cli.root)?;
        let history = History::record(&state, &sample)?;
        say!(
            "Recorded {} loaded modules and {} hardware IDs. {} modules seen so far.",
            sample.modules.len(),
            sample.hardware.len(),
            history.modules.len()
        );
        // Only when it would disturb nobody, or be disturbed itself.
        let timed = history.days.get(&(sample.time / DAY)).is_some_and(|d| d.cores.values().any(|c| c.speed.is_some()));
        if cli.root == std::path::Path::new("/") && !timed && idle() {
            History::record_speeds(&state, sample.time, &cores::measure(&cores::read(&cli.root))?)?;
            say!("Timed each core, as once a day.");
        }
        return Ok(());
    }
    if let Command::Cores { measure } = cli.command {
        if measure {
            History::record_speeds(&state, sample::now()?, &cores::measure(&cores::read(&cli.root))?)?;
        }
        cores::show(&cli.root, &History::load(&state)?);
        return Ok(());
    }

    let config = config()?;
    let history = History::load(&state)?;
    if let Command::Harden { command } = cli.command {
        let kernels = match cli.kernel {
            Some(release) => vec![release],
            None => harden::installed_kernels(&cli.root),
        };
        return harden::run(command, &cli.root, history, &config, &kernels);
    }
    if history.days.is_empty() {
        bail!("nothing recorded yet. Run `whittle record` first");
    }
    if let Command::Status = cli.command {
        return status(&cli.root, &history, &config);
    }

    let release = match &cli.kernel {
        Some(release) => release.clone(),
        None => sample::release(&cli.root)?,
    };
    let cat = Catalog::load(&cli.root, &release)?;
    match cli.command {
        Command::Plan { list, json } => {
            let plan = plan::make(&cat, &history, &config);
            if json {
                say!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                show_plan(&cat, &plan, &history, &config, list);
            }
        }
        Command::Why { module } => why(&cat, &history, &config, &module)?,
        Command::Backtest { after } => backtest(&cat, &history, &config, after as usize)?,
        _ => unreachable!("handled above"),
    }
    Ok(())
}

/// Under a quarter of the processor was busy over the last minute.
fn idle() -> bool {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let load: Option<f64> = load.split_whitespace().next().and_then(|l| l.parse().ok());
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    load.is_some_and(|l| l < cores as f64 / 4.0)
}

fn status(root: &std::path::Path, history: &History, config: &Config) -> Result<()> {
    let now = Sample::take(root)?;
    let held: u64 = now.modules.iter().map(|(_, size)| size).sum();
    say!("Kernel        {}", now.release);
    say!("Loaded now    {} modules, holding {} of memory", now.modules.len(), bytes(held));
    say!("Ever seen     {} modules, {} hardware IDs", history.modules.len(), history.hardware.len());
    say!("Learning      {}", readiness(history, config));

    say!("\nTime with something waiting on:");
    say!("  day          samples     cpu  memory    disk   least free RAM  most swap");
    for (day, d) in history.days.iter().rev().take(7).rev() {
        let share = |us: u64| match d.covered {
            0 => "-".to_string(),
            secs => format!("{:.1}%", us as f64 / 1e4 / secs as f64),
        };
        say!(
            "  {:<12}{:>8}{:>8}{:>8}{:>8}{:>17}{:>11}",
            date(*day),
            d.samples,
            share(d.stalls.cpu),
            share(d.stalls.memory),
            share(d.stalls.io),
            bytes(d.min_available_kb * 1024),
            bytes(d.max_swap_kb * 1024)
        );
    }
    Ok(())
}

fn show_plan(cat: &Catalog, plan: &Plan, history: &History, config: &Config, list: bool) {
    let size = |names: &mut dyn Iterator<Item = &String>| -> u64 {
        names.map(|n| cat.modules[n].size).sum()
    };
    say!("Kernel {}, {} modules\n", plan.release, cat.modules.len());

    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for why in plan.keep.values() {
        *reasons
            .entry(match why {
                Keep::Config => "you asked to keep them",
                Keep::Used => "seen in use",
                Keep::Hardware(_) => "match this machine's hardware",
                Keep::Protected(_) => "protected",
                Keep::Needed(_) => "needed by another kept module",
            })
            .or_default() += 1;
    }
    say!("Keep {} ({} on disk)", plan.keep.len(), bytes(size(&mut plan.keep.keys())));
    for (why, count) in sorted(reasons) {
        say!("  {count:>5}  {why}");
    }

    say!("\nCould block {} ({} on disk)", plan.block.len(), bytes(size(&mut plan.block.keys())));
    let count = |reach| plan.block.values().filter(|r| **r == reach).count();
    say!("  {:>5}  could be loaded by any program that asks", count(Reach::Software));
    say!("  {:>5}  drive hardware that was not seen here", count(Reach::Hardware));
    say!("  {:>5}  are parts of such drivers", count(Reach::Driver));

    let mut areas: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for name in plan.block.keys() {
        areas.entry(cat.modules[name].area()).or_default().push(name);
    }
    let counts = sorted(areas.iter().map(|(a, n)| (a.as_str(), n.len())).collect());
    if list {
        for (area, _) in counts {
            say!("\n{area}");
            for name in &areas[area] {
                say!("  {name}");
            }
        }
    } else {
        say!("\nMostly from:");
        for (area, count) in counts.into_iter().take(10) {
            say!("  {count:>5}  {area}");
        }
    }
    say!("\n{}", readiness(history, config));
    say!("Blocking makes less kernel code reachable. It does not make the machine faster.");
    let refused = |level| plan::refused(cat, plan, level).len();
    say!("\nTo block them, see `whittle harden --help`. harden = \"software\" would refuse {} for this", refused(Level::Software));
    say!("kernel, and leaves everything that hardware may need. harden = \"all\" would refuse {}.", refused(Level::All));
}

fn why(cat: &Catalog, history: &History, config: &Config, asked: &str) -> Result<()> {
    let plan = plan::make(cat, history, config);
    let names = cat.resolve(asked);
    if names.is_empty() {
        if cat.builtin.contains(&normalize(asked)) {
            say!("{asked} is built into kernel {}, so it cannot be blocked.", cat.release);
            return Ok(());
        }
        bail!("kernel {} has no module called {asked}", cat.release);
    }
    for name in names {
        let module = &cat.modules[&name];
        say!("{name}  ({}, {} on disk)", module.path, bytes(module.size));
        if let Some(seen) = history.modules.get(&name) {
            say!("  Seen from {} to {}.", date(seen.first / DAY), date(seen.last / DAY));
        }
        match plan.block.get(&name) {
            Some(Reach::Hardware) => say!("  Could be blocked. It drives hardware that was not seen here."),
            Some(Reach::Software) => say!("  Could be blocked. Any program could have it loaded now."),
            Some(Reach::Driver) => say!("  Could be blocked. It is part of drivers for other hardware."),
            None => {
                // Follow "needed by" up to the module that has a reason of its own.
                let mut at = name;
                loop {
                    match &plan.keep[&at] {
                        Keep::Needed(by) => {
                            say!("  {at} is needed by {by}.");
                            at = by.clone();
                            continue;
                        }
                        Keep::Config => say!("  Kept: your config keeps {at}."),
                        Keep::Used => say!("  Kept: {at} has been in use."),
                        Keep::Hardware(id) => say!("  Kept: {at} drives a device here ({id})."),
                        Keep::Protected(what) => say!("  Kept: {at} is protected ({what})."),
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}

fn backtest(cat: &Catalog, history: &History, config: &Config, after: usize) -> Result<()> {
    let days: Vec<u64> = history.days.keys().copied().collect();
    if days.len() <= after {
        bail!(
            "needs more than {after} recorded days, and there {} {} so far",
            if days.len() == 1 { "is" } else { "are" },
            days.len()
        );
    }
    let cutoff = days[after - 1];
    let level = config.harden.unwrap_or(Level::Software);
    let missed = plan::missed(cat, history, config, level, cutoff);
    say!("Had blocking started after {}, over the {} recorded days since:\n", date(cutoff), days.len() - after);
    for name in &missed {
        say!("  {}  {name}", date(history.modules[name].first / DAY));
    }
    match missed.len() {
        0 => say!("Nothing that was used would have been refused."),
        n => say!("\n{n} would have been refused, until you allowed {}.", if n == 1 { "it" } else { "them" }),
    }
    Ok(())
}

fn readiness(history: &History, config: &Config) -> String {
    let (days, quiet) = (history.days.len(), history.quiet_days());
    if history.ready(config) {
        format!("Ready: {days} days recorded, the last {quiet} with nothing new.")
    } else if days < config.learn_days {
        format!("Still learning: day {days} of {}.", config.learn_days)
    } else {
        format!(
            "Still learning: new modules keep turning up ({quiet} quiet days of {}).",
            config.quiet_days
        )
    }
}

/// Largest first.
fn sorted(counts: BTreeMap<&str, usize>) -> Vec<(&str, usize)> {
    let mut list: Vec<_> = counts.into_iter().collect();
    list.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    list
}

fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{} KiB", n / 1024),
        1_048_576..1_073_741_824 => format!("{:.1} MiB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GiB", n as f64 / 1_073_741_824.0),
    }
}

/// Days since 1970 as YYYY-MM-DD.
fn date(day: u64) -> String {
    let leap = |y: u64| (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
    let (mut year, mut left) = (1970, day);
    while left >= 365 + leap(year) as u64 {
        left -= 365 + leap(year) as u64;
        year += 1;
    }
    let mut month = 1;
    for len in [31, 28 + leap(year) as u64, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if left < len {
            break;
        }
        left -= len;
        month += 1;
    }
    format!("{year}-{month:02}-{:02}", left + 1)
}

fn user_dir(var: &str, fallback: &str) -> Result<PathBuf> {
    match std::env::var_os(var).filter(|v| !v.is_empty()) {
        Some(dir) => Ok(dir.into()),
        None => {
            Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(fallback))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::date;

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(11016), "2000-02-29");
        assert_eq!(date(20811), "2026-12-24");
    }
}
