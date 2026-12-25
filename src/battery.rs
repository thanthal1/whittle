//! What drains the battery, and whether the settings that are said to save power do so here.
//!
//! A battery reports an average over the last ten seconds or more, so a reading taken right
//! after a change says little. Everything is measured in turns, with time to settle, and only
//! a difference that stands out from the noise counts.

use crate::bench::stats;
use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Subcommand)]
pub enum Battery {
    /// Measure what settings save, in turns with how it is now. Puts everything back
    Try {
        /// Which ones, by the names `whittle battery` shows [default: all of them, together]
        settings: Vec<String>,
        /// How many times to measure each way
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(3..))]
        rounds: u32,
        /// Seconds to wait after each change until the battery's own average has caught up
        #[arg(long, default_value_t = 20)]
        settle: u64,
        /// Seconds to measure after that
        #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u64).range(1..))]
        measure: u64,
    },
}

/// Something that can be set to use less power, and is not.
struct Setting {
    name: &'static str,
    files: Vec<PathBuf>,
    saving: &'static str,
    why: &'static str,
}

/// Devices that other tools leave alone as well, because some of them misbehave.
const LEAVE_AWAKE: &[&str] = &["mei_me", "nouveau", "radeon", "xhci_hcd"];

fn settings(root: &Path) -> Vec<Setting> {
    let read = |path: &Path| fs::read_to_string(path).map(|t| t.trim().to_string()).unwrap_or_default();
    let list = |dir: &str| -> Vec<PathBuf> {
        let mut all: Vec<_> = fs::read_dir(root.join(dir)).into_iter().flatten().flatten().map(|e| e.path()).collect();
        all.sort();
        all
    };
    let mut found = vec![];
    let mut add = |name, files: Vec<PathBuf>, saving, why| {
        if !files.is_empty() {
            found.push(Setting { name, files, saving, why });
        }
    };
    let one = |path: &str, wanted: &dyn Fn(&str) -> bool| -> Vec<PathBuf> {
        let path = root.join(path);
        if path.exists() && wanted(&read(&path)) { vec![path] } else { vec![] }
    };
    add("watchdog", one("proc/sys/kernel/nmi_watchdog", &|v| v == "1"), "0",
        "Checks whether a core hangs, by waking each now and then. Without it, such a rare crash \
         leaves less of a trace.");
    add("writeback", one("proc/sys/vm/dirty_writeback_centisecs", &|v| v.parse::<u32>().is_ok_and(|n| n > 0 && n < 1500)), "1500",
        "Writes to the disk every 15 seconds instead of 5. A crash or an empty battery can then \
         lose more of what was just saved.");
    add("pci-link", one("sys/module/pcie_aspm/parameters/policy", &|v| !v.contains("[powersupersave]") && v.contains("powersupersave")), "powersupersave",
        "Lets the links to the SSD, Wi-Fi and others sleep more deeply. A few devices don't take \
         it well.");
    let asleep = |dir: &Path| {
        let driver = fs::read_link(dir.join("driver")).ok().and_then(|d| d.file_name()?.to_str().map(String::from));
        read(&dir.join("power/control")) == "on" && !driver.is_some_and(|d| LEAVE_AWAKE.contains(&d.as_str()))
    };
    add("pci-sleep", list("sys/bus/pci/devices").into_iter().filter(|d| asleep(d)).map(|d| d.join("power/control")).collect(), "auto",
        "Lets devices inside the computer sleep while nothing uses them.");
    add("sound", one("sys/module/snd_hda_intel/parameters/power_save", &|v| v == "0"), "10",
        "Lets the sound chip sleep after ten silent seconds. Some click when they wake.");
    let links = list("sys/class/scsi_host").into_iter().map(|d| d.join("link_power_management_policy"));
    add("sata-link", links.filter(|f| ["max_performance", "medium_power"].contains(&read(f).as_str())).collect(), "med_power_with_dipm",
        "Lets the links to SATA disks sleep.");
    found
}

/// Puts settings back when it goes, whatever happens.
struct Before(Vec<(PathBuf, String)>);

impl Before {
    fn set(chosen: &[Setting]) -> Result<Before> {
        let mut before = Before(vec![]);
        for (file, saving) in chosen.iter().flat_map(|s| s.files.iter().map(|f| (f, s.saving))) {
            let now = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
            // Where it lists what there is, the one in brackets is set.
            let now = now.split_once('[').and_then(|(_, rest)| Some(rest.split_once(']')?.0)).unwrap_or(now.trim());
            before.0.push((file.clone(), now.to_string()));
            fs::write(file, saving).with_context(|| format!("setting {} to {saving}", file.display()))?;
        }
        Ok(before)
    }
}

impl Drop for Before {
    fn drop(&mut self) {
        for (file, was) in self.0.iter().rev() {
            if let Err(e) = fs::write(file, was) {
                eprintln!("whittle: could not set {} back to {was}: {e}", file.display());
            }
        }
    }
}

struct Pack {
    /// Watts it gives right now.
    power: f64,
    /// Watt-hours it holds now, when full, and when it was new.
    now: f64,
    full: f64,
    new: f64,
    discharging: bool,
}

/// All of the computer's own batteries together.
fn pack(root: &Path) -> Result<Pack> {
    let mut all = Pack { power: 0.0, now: 0.0, full: 0.0, new: 0.0, discharging: false };
    let mut any = false;
    for dir in fs::read_dir(root.join("sys/class/power_supply")).into_iter().flatten().flatten().map(|e| e.path()) {
        let text = |file: &str| fs::read_to_string(dir.join(file)).map(|t| t.trim().to_string()).unwrap_or_default();
        // A wireless mouse has a battery too.
        if text("type") != "Battery" || text("scope") == "Device" {
            continue;
        }
        any = true;
        let number = |file: &str| text(file).parse::<f64>().ok().map(|n| n.abs() / 1e6);
        let volts = number("voltage_now").unwrap_or(0.0);
        // Some count in charge instead of energy.
        let of = |energy: &str, charge: &str| number(energy).or(number(charge).map(|c| c * volts)).unwrap_or(0.0);
        all.power += of("power_now", "current_now");
        all.now += of("energy_now", "charge_now");
        all.full += of("energy_full", "charge_full");
        all.new += of("energy_full_design", "charge_full_design");
        all.discharging |= text("status") == "Discharging";
    }
    ensure!(any, "no battery found");
    Ok(all)
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn wait(seconds: u64) -> Result<()> {
    for _ in 0..seconds * 10 {
        ensure!(!STOP.load(Ordering::Relaxed), "stopped. Everything is as it was");
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn draw(settle: u64, measure: u64) -> Result<f64> {
    wait(settle)?;
    let mut total = 0.0;
    for _ in 0..measure {
        wait(1)?;
        let pack = pack(Path::new("/"))?;
        ensure!(pack.discharging, "it was plugged in meanwhile");
        total += pack.power;
    }
    Ok(total / measure as f64)
}

pub fn run(command: Option<Battery>, root: &Path) -> Result<()> {
    match command {
        None => show(root),
        Some(Battery::Try { settings, rounds, settle, measure }) => try_them(&settings, rounds, settle, measure),
    }
}

fn show(root: &Path) -> Result<()> {
    let pack = pack(root)?;
    say!("Battery  {:.0} of {:.0} Wh", pack.now, pack.full);
    if pack.new > 0.0 {
        say!("Health   holds {:.0}% of what it did when new", pack.full / pack.new * 100.0);
    }
    if pack.discharging && pack.power > 0.0 {
        say!("Drain    {:.1} W, so {:.1} hours are left at this rate", pack.power, pack.now / pack.power);
    }
    let all = settings(root);
    if all.is_empty() {
        say!("\nEvery setting that whittle knows of is at its saving value.");
        return Ok(());
    }
    say!("\nMight save power");
    for s in &all {
        say!("\n  {}", s.name);
        for line in crate::tune::wrap(s.why, 76) {
            say!("    {line}");
        }
        for file in s.files.iter().take(3) {
            say!("    {}: {} -> {}", file.display(), fs::read_to_string(file).unwrap_or_default().trim(), s.saving);
        }
        if s.files.len() > 3 {
            say!("    and {} more like it", s.files.len() - 3);
        }
    }
    say!("\nWhether any does here, `sudo whittle battery try` measures. Nothing has been changed.");
    Ok(())
}

fn try_them(names: &[String], rounds: u32, settle: u64, measure: u64) -> Result<()> {
    let root = Path::new("/");
    let mut chosen = settings(root);
    if let Some(unknown) = names.iter().find(|n| !chosen.iter().any(|s| s.name == *n)) {
        bail!("{unknown} is not among those that `whittle battery` shows");
    }
    chosen.retain(|s| names.is_empty() || names.iter().any(|n| n == s.name));
    ensure!(!chosen.is_empty(), "every setting is at its saving value already");
    // SAFETY: only asks for a number.
    ensure!(unsafe { libc::geteuid() } == 0, "changing these settings needs root. Use sudo");
    let start = pack(root)?;
    ensure!(start.discharging, "this only works on battery. Unplug it first");
    ensure!(start.power > 0.0, "this battery does not tell how much it gives");
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only sets a flag.
        unsafe { libc::signal(signal, stop as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    // Leaves out what this machine refuses, such as links that the firmware has kept to itself.
    chosen.retain(|s| match Before::set(std::slice::from_ref(s)) {
        Ok(_) => true,
        Err(e) => {
            say!("Leaving out {}: {e:#}", s.name);
            false
        }
    });
    ensure!(!chosen.is_empty(), "none of them can be set here");
    let minutes = (rounds as u64 * 2 * (settle + measure)).div_ceil(60);
    let list: Vec<&str> = chosen.iter().map(|s| s.name).collect();
    say!("Measuring {} for {minutes} minutes. Leave the computer alone meanwhile.", list.join(", "));

    let (mut without, mut with) = (vec![], vec![]);
    for round in 0..rounds {
        // Which goes first swaps, since a battery's drain drifts.
        for saving in [round % 2 == 1, round % 2 == 0] {
            let before = saving.then(|| Before::set(&chosen)).transpose()?;
            let watts = draw(settle, measure)?;
            drop(before);
            if saving { with.push(watts) } else { without.push(watts) }
        }
        say!("  round {}: {:.2} W as it is, {:.2} W with them", round + 1, without[round as usize], with[round as usize]);
    }
    verdict(&without, &with, start.full);
    say!("Everything is as it was.");
    Ok(())
}

fn verdict(without: &[f64], with: &[f64], full: f64) {
    let (a, b) = (stats::median(without), stats::median(with));
    let Some(change) = stats::paired(without, with, 0.05, 0.0) else { return };
    let percent = |share: f64| format!("{:+.1}%", share * 100.0);
    say!("\n{a:.2} W as it is, {b:.2} W with them: {} ({} to {})",
        percent(change.estimate), percent(change.low), percent(change.high));
    if change.high < 0.0 {
        say!("They save power. A full battery would last {:.1} hours instead of {:.1}.", full / b, full / a);
    } else if change.low > 0.0 {
        say!("They use more power.");
    } else {
        say!("That is no more than chance would do, so there is no reason to change them.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("whittle-battery-{name}-{}", std::process::id()));
        for (file, text) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        root
    }

    #[test]
    fn finds_what_could_be_set_and_puts_it_back() {
        let root = machine("settings", &[
            ("proc/sys/kernel/nmi_watchdog", "1\n"),
            ("proc/sys/vm/dirty_writeback_centisecs", "1500\n"),
            ("sys/module/pcie_aspm/parameters/policy", "[default] performance powersave powersupersave \n"),
            ("sys/bus/pci/devices/a/power/control", "on\n"),
            ("sys/bus/pci/devices/b/power/control", "auto\n"),
            ("sys/bus/pci/devices/c/power/control", "on\n"),
        ]);
        std::os::unix::fs::symlink("../drivers/mei_me", root.join("sys/bus/pci/devices/c/driver")).unwrap();
        let all = settings(&root);
        assert_eq!(all.iter().map(|s| s.name).collect::<Vec<_>>(), ["watchdog", "pci-link", "pci-sleep"]);
        assert_eq!(all[2].files.len(), 1, "one is asleep, and one is better left alone");
        let before = Before::set(&all).unwrap();
        let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();
        assert_eq!(read("sys/module/pcie_aspm/parameters/policy"), "powersupersave");
        assert_eq!(read("proc/sys/kernel/nmi_watchdog"), "0");
        drop(before);
        assert_eq!(read("sys/module/pcie_aspm/parameters/policy"), "default");
        assert_eq!(read("sys/bus/pci/devices/a/power/control"), "on");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_batteries_of_both_kinds() {
        let root = machine("pack", &[
            ("sys/class/power_supply/BAT0/type", "Battery\n"),
            ("sys/class/power_supply/BAT0/status", "Discharging\n"),
            ("sys/class/power_supply/BAT0/power_now", "5000000\n"),
            ("sys/class/power_supply/BAT0/energy_full", "40000000\n"),
            ("sys/class/power_supply/BAT1/type", "Battery\n"),
            ("sys/class/power_supply/BAT1/status", "Unknown\n"),
            // Some count what flows out as less than nothing.
            ("sys/class/power_supply/BAT1/current_now", "-500000\n"),
            ("sys/class/power_supply/BAT1/voltage_now", "10000000\n"),
            ("sys/class/power_supply/BAT1/charge_full", "2000000\n"),
            ("sys/class/power_supply/mouse/type", "Battery\n"),
            ("sys/class/power_supply/mouse/scope", "Device\n"),
            ("sys/class/power_supply/mouse/power_now", "9000000\n"),
        ]);
        let pack = pack(&root).unwrap();
        assert_eq!((pack.power, pack.full, pack.discharging), (10.0, 60.0, true));
        fs::remove_dir_all(root).unwrap();
    }
}
