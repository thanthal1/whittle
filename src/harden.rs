//! Refuses to load kernel modules this machine never needed, for security. It does not make
//! anything faster.
//!
//! Most modules load on request, and any program may ask: opening a socket of a rare kind
//! loads the code for it, with whatever holes it has. Each blocked module gets a rule in one
//! modprobe file, which every way of loading heeds: the kernel, udev and `modprobe`. The rule
//! notes the refusal in the kernel log and fails. No module is moved or changed, so updates
//! work as before, and removing the file undoes everything.
//!
//! It guards against ordinary programs and users. Root can always go around it.

use crate::catalog::{normalize, Catalog};
use crate::config::{Config, Level};
use crate::history::History;
use crate::plan;
use crate::sample::Sample;
use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// The first is for good, and hides the second, which is emptied at every start.
const PLACES: [&str; 2] = ["etc/modprobe.d/whittle.conf", "run/modprobe.d/whittle.conf"];
/// Where others may have rules of their own.
const RULES: [&str; 5] =
    ["etc/modprobe.d", "run/modprobe.d", "usr/local/lib/modprobe.d", "usr/lib/modprobe.d", "lib/modprobe.d"];
const REFUSED: &str = "whittle refused ";
/// Remembered in the file itself, so there is nothing else to keep in step.
const ALLOWED: &str = "# allowed: ";
const KERNELS: &str = "# kernels: ";

#[derive(Subcommand)]
pub enum Harden {
    /// Block what the `harden` setting in the config says, or bring that up to date
    On {
        /// Only until the next restart, to try it
        #[arg(long)]
        until_restart: bool,
        /// Do not wait until enough days are recorded
        #[arg(long)]
        now: bool,
        /// Print the rules and change nothing. For systems whose settings live elsewhere
        #[arg(long)]
        print: bool,
    },
    /// Load anything again
    Off,
    /// Show what is blocked, and what has been refused since startup
    Status,
    /// Let these load again, with all they need
    Allow {
        #[arg(required = true)]
        modules: Vec<String>,
    },
}

pub fn run(command: Harden, root: &Path, history: History, config: &Config, kernels: &[String]) -> Result<()> {
    match command {
        Harden::On { until_restart, now, print } => {
            let Some(level) = config.harden else {
                bail!(
                    "not set up. Add one of these to the config file, ~/.config/whittle/config.toml:\n  \
                     harden = \"software\"  # what programs could ask for\n  \
                     harden = \"all\"       # drivers for hardware you have not used as well"
                )
            };
            if !now && !print && !history.ready(config) {
                bail!(
                    "{} To start anyway, add --now",
                    crate::readiness(&history, config)
                );
            }
            let allowed = Rules::installed(root).map(|r| r.allowed).unwrap_or_default();
            let rules = Rules::make(root, history, config, level, allowed, kernels)?;
            if print {
                say!("{}", rules.text().trim_end());
                return Ok(());
            }
            // modprobe reads only the first of two files with the same name.
            ensure!(!until_restart || !root.join(PLACES[0]).exists(), "it is already on for good");
            let place = PLACES[until_restart as usize];
            write(&root.join(place), &rules.text())?;
            say!("Blocked {} modules{}.", rules.block.len(), if until_restart { " until you restart" } else { "" });
            say!("If something stops working, `whittle harden status` shows what was refused, and");
            say!("`whittle harden allow NAME` lets it load again.");
            if !until_restart {
                say!("If the machine ever fails to start, add whittle=off to the kernel command line.");
            }
        }
        Harden::Off => {
            let mut any = false;
            for place in PLACES.map(|p| root.join(p)).iter().filter(|p| p.exists()) {
                as_root("rm -- \"$1\"", place, "")?;
                any = true;
            }
            say!("{}", if any { "Off. Anything can load again." } else { "It was not on." });
        }
        Harden::Status => status(root, config),
        Harden::Allow { modules } => allow(root, &modules, kernels)?,
    }
    Ok(())
}

struct Rules {
    block: BTreeSet<String>,
    allowed: BTreeSet<String>,
    kernels: Vec<String>,
}

impl Rules {
    fn make(
        root: &Path, mut history: History, config: &Config, level: Level, allowed: BTreeSet<String>,
        kernels: &[String],
    ) -> Result<Rules> {
        // What is loaded right now is in use, recorded or not.
        history.add(&Sample::take(root)?);
        let mut config = config.clone();
        config.keep.extend(allowed.iter().cloned());

        let (mut block, mut open) = (BTreeSet::new(), others(root));
        for release in kernels {
            let cat = Catalog::load(root, release)?;
            let refused = plan::refused(&cat, &plan::make(&cat, &history, &config), level);
            open.extend(cat.modules.keys().filter(|name| !refused.contains(*name)).cloned());
            block.extend(refused);
        }
        // A rule goes by name, so one kernel needing it decides for all.
        block.retain(|name| !open.contains(name));
        Ok(Rules { block, allowed, kernels: kernels.to_vec() })
    }

    fn text(&self) -> String {
        let mut text = String::from(
            "# Written by `whittle harden`, which replaces it. Do not edit.\n\
             # Modules this machine never needed are not loaded. To undo: whittle harden off,\n\
             # or start once with whittle=off on the kernel command line.\n",
        );
        text += &format!("{KERNELS}{}\n", self.kernels.join(" "));
        if !self.allowed.is_empty() {
            text += &format!("{ALLOWED}{}\n", self.allowed.iter().cloned().collect::<Vec<_>>().join(" "));
        }
        for name in &self.block {
            // Only what every shell has built in, since this also runs early at startup, and
            // failing for any reason means the module stays out.
            text += &format!(
                "install {name} read -r c </proc/cmdline; case \" $c \" in *\" whittle=off \"*) \
                 exec modprobe --ignore-install {name};; esac; echo \"{REFUSED}{name}\" >/dev/kmsg; false\n"
            );
        }
        text
    }

    fn parse(text: &str) -> Rules {
        let list = |start: &str| -> Vec<String> {
            let line = text.lines().find_map(|l| l.strip_prefix(start)).unwrap_or("");
            line.split_whitespace().map(String::from).collect()
        };
        Rules {
            block: installs(text).collect(),
            allowed: list(ALLOWED).into_iter().collect(),
            kernels: list(KERNELS),
        }
    }

    /// The rules in force.
    fn installed(root: &Path) -> Option<Rules> {
        PLACES.iter().find_map(|p| fs::read_to_string(root.join(p)).ok()).map(|text| Rules::parse(&text))
    }
}

/// The modules that have an `install` rule.
fn installs(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().filter_map(|l| l.trim_start().strip_prefix("install ")?.split_whitespace().next().map(normalize))
}

/// Modules for which someone else already says how to load them.
fn others(root: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for file in RULES.iter().filter_map(|d| fs::read_dir(root.join(d)).ok()).flatten().flatten() {
        if file.file_name() != "whittle.conf" && file.path().extension().is_some_and(|e| e == "conf") {
            found.extend(installs(&fs::read_to_string(file.path()).unwrap_or_default()));
        }
    }
    found
}

fn allow(root: &Path, asked: &[String], kernels: &[String]) -> Result<()> {
    ensure!(Rules::installed(root).is_some(), "nothing is blocked");
    let cats = kernels.iter().map(|k| Catalog::load(root, k)).collect::<Result<Vec<_>>>()?;
    let mut free = BTreeSet::new();
    for name in asked {
        let found: Vec<String> = cats.iter().flat_map(|cat| cat.resolve(name)).collect();
        ensure!(!found.is_empty(), "there is no module called {name}");
        free.extend(found);
    }
    let mut needed = free.clone();
    cats.iter().for_each(|cat| cat.add_needed(&mut needed));
    for place in PLACES.map(|p| root.join(p)) {
        let Ok(text) = fs::read_to_string(&place) else { continue };
        let mut rules = Rules::parse(&text);
        rules.block.retain(|name| !needed.contains(name));
        rules.allowed.extend(free.iter().cloned());
        write(&place, &rules.text())?;
    }
    let names: Vec<String> = free.into_iter().collect();
    say!("Allowed {}. It loads the next time something asks for it.", names.join(", "));
    Ok(())
}

fn status(root: &Path, config: &Config) {
    let Some(rules) = Rules::installed(root) else {
        say!("Off. Nothing is blocked.");
        if config.harden.is_some() {
            say!("The config asks for it. Turn it on with `whittle harden on`.");
        }
        return;
    };
    let for_good = root.join(PLACES[0]).exists();
    say!("On{}. {} modules are blocked.", if for_good { "" } else { " until you restart" }, rules.block.len());
    if off_this_time(root) {
        say!("Not this time: the kernel was started with whittle=off, so everything loads.");
    }
    if !rules.allowed.is_empty() {
        say!("Allowed by you: {}", rules.allowed.iter().cloned().collect::<Vec<_>>().join(", "));
    }
    let new: Vec<String> = installed_kernels(root).into_iter().filter(|k| !rules.kernels.contains(k)).collect();
    if !new.is_empty() {
        say!("Kernel {} was installed since. Run `whittle harden on` to cover it.", new.join(", "));
    }
    // Without these it can still say what the log holds.
    let cat = crate::sample::release(root).and_then(|release| Catalog::load(root, &release)).unwrap_or_default();
    let mut waiting: BTreeSet<String> =
        Sample::take(root).map(|s| s.hardware).unwrap_or_default().iter().flat_map(|id| cat.resolve(id)).collect();
    waiting.retain(|name| rules.block.contains(name));
    // What is connected explains a refusal better than all that could have asked.
    let mut parts = wholes(&cat, &rules.block);
    parts.extend(wholes(&cat, &waiting));
    match kernel_log() {
        None => say!("\nCould not read the kernel log, which tells what was refused."),
        Some(log) => {
            let refused = refusals(&log, &rules.block);
            say!("\nRefused since startup:{}", if refused.is_empty() { " nothing" } else { "" });
            for (name, times) in refused {
                // The log names whichever part of a driver came first.
                let whole = parts.get(&name).map_or(String::new(), |w| format!(", part of {w}"));
                say!("  {name:<24} {times} time{}{whole}", if times == 1 { "" } else { "s" });
            }
        }
    }
    if !waiting.is_empty() {
        say!("\nConnected hardware whose driver is blocked: {}", waiting.into_iter().collect::<Vec<_>>().join(", "));
    }
}

/// For modules that nothing asks for directly, up to three that need them.
fn wholes(cat: &Catalog, blocked: &BTreeSet<String>) -> BTreeMap<String, String> {
    let asked_for = |name: &String| cat.modules.get(name).is_some_and(|m| m.hardware || m.software);
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in blocked.iter().filter(|n| asked_for(n)) {
        let mut needed = BTreeSet::from([name.clone()]);
        cat.add_needed(&mut needed);
        for part in needed.into_iter().filter(|p| !asked_for(p)) {
            found.entry(part).or_default().push(name.clone());
        }
    }
    let short = |names: Vec<String>| match names.len() {
        0..=3 => names.join(" or "),
        n => format!("{n} modules"),
    };
    found.into_iter().map(|(part, names)| (part, short(names))).collect()
}

fn off_this_time(root: &Path) -> bool {
    let line = fs::read_to_string(root.join("proc/cmdline")).unwrap_or_default();
    line.split_whitespace().any(|word| word == "whittle=off")
}

fn kernel_log() -> Option<String> {
    // Whichever this user may read.
    [("journalctl", &["-k", "-b", "-q", "-o", "cat"][..]), ("dmesg", &[])].iter().find_map(|(tool, args)| {
        let out = Command::new(tool).args(*args).stderr(Stdio::null()).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success() && !text.is_empty()).then_some(text)
    })
}

fn refusals(log: &str, blocked: &BTreeSet<String>) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for line in log.lines() {
        let name = line.split_once(REFUSED).map(|(_, name)| name.trim());
        if let Some(name) = name.filter(|n| blocked.contains(*n)) {
            *found.entry(name.to_string()).or_default() += 1;
        }
    }
    found
}

/// Every kernel here that has modules.
pub fn installed_kernels(root: &Path) -> Vec<String> {
    let mut found = BTreeSet::new();
    for dir in crate::catalog::MODULE_DIRS.iter().filter_map(|d| fs::read_dir(root.join(d)).ok()).flatten().flatten() {
        if dir.path().join("modules.dep").exists() {
            found.extend(dir.file_name().to_str().map(String::from));
        }
    }
    found.into_iter().collect()
}

fn write(path: &Path, text: &str) -> Result<()> {
    // Renamed into place, and modprobe only reads names that end in .conf.
    as_root(
        "umask 022 && mkdir -p -- \"${1%/*}\" && cat >\"$1.new\" && mv -- \"$1.new\" \"$1\"",
        path,
        text,
    )
}

/// Runs a small script with one path and some input, asking for a password if need be.
fn as_root(script: &str, path: &Path, input: &str) -> Result<()> {
    // SAFETY: this cannot fail and touches no memory of ours.
    let root = unsafe { libc::geteuid() } == 0;
    let writable = || {
        let folder = path.ancestors().skip(1).find(|p| p.exists()).and_then(|p| p.to_str());
        folder.and_then(|p| std::ffi::CString::new(p).ok()).is_some_and(|p| {
            // SAFETY: a valid string that outlives the call.
            unsafe { libc::access(p.as_ptr(), libc::W_OK) == 0 }
        })
    };
    let mut command = if root || writable() {
        Command::new("sh")
    } else {
        let tools = ["sudo", "doas", "run0"];
        let has = |tool: &&&str| {
            std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).exists()))
        };
        let tool = tools.iter().find(has).context("this needs root, and there is no sudo, doas or run0")?;
        eprintln!("This needs root, so it asks through {tool}.");
        let mut command = Command::new(tool);
        command.arg("sh");
        command
    };
    let mut child = command.args(["-c", script, "whittle"]).arg(path).stdin(Stdio::piped()).spawn()?;
    child.stdin.take().expect("it was asked for").write_all(input.as_bytes())?;
    ensure!(child.wait()?.success(), "could not change {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_survive_being_written_and_read() {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        let rules = Rules { block: set(&["sctp", "tipc"]), allowed: set(&["rds"]), kernels: vec!["6.1".into()] };
        let again = Rules::parse(&rules.text());
        assert_eq!((again.block, again.allowed, again.kernels), (rules.block, rules.allowed, rules.kernels));
    }

    #[test]
    fn counts_only_what_is_blocked() {
        let blocked = BTreeSet::from(["tipc".to_string()]);
        let log = "[  1.0] whittle refused tipc\n[ 2.0] whittle refused made-up\nother\nwhittle refused tipc\n";
        assert_eq!(refusals(log, &blocked), BTreeMap::from([("tipc".to_string(), 2)]));
    }
}
