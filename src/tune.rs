//! Looks at the processor, memory, swap and their settings, and suggests what to try. It
//! only reads.

use anyhow::{Context, Result};
use serde::Serialize;
use std::fs;
use std::path::Path;

const GIB: u64 = 1 << 30;
/// Machines up to this size are the ones that run short of memory in ordinary use.
const SMALL: u64 = 9 * GIB;

/// What the suggestions are based on.
#[derive(Debug, Clone, Serialize)]
pub struct Machine {
    ram: u64,
    swaps: Vec<Swap>,
    /// Whether the kernel compresses pages on their way to swap.
    zswap: bool,
    swappiness: u64,
    /// Most unwritten data allowed to pile up, in bytes.
    dirty_limit: u64,
    /// The disk that holds the system is a hard disk, eMMC or SD card.
    slow_disk: bool,
    /// Something limits unwritten data for each slow disk as it appears.
    disks_capped: bool,
    /// The system is on a disk that wants to hear which space is free, and nothing tells it.
    untrimmed: bool,
    /// Kill a program rather than thrash, when this many milliseconds of recent use no
    /// longer fit. Missing on kernels without the multi-generational LRU.
    thrash_guard: Option<u64>,
    processor: Processor,
}

#[derive(Debug, Clone, Default, Serialize)]
struct Processor {
    driver: String,
    governor: String,
    /// What the hardware is told to weigh speed against, where it picks the speed itself.
    preference: Option<String>,
    turbo_off: bool,
    on_battery: bool,
    /// power-profiles-daemon is there to change the preference with.
    has_modes: bool,
}

impl Processor {
    fn read(root: &Path) -> Processor {
        let read = |path: &str| fs::read_to_string(root.join(path)).map(|t| t.trim().to_string()).ok();
        let cpu = |file: &str| read(&format!("sys/devices/system/cpu/{file}"));
        let supplies: Vec<(String, bool)> = fs::read_dir(root.join("sys/class/power_supply"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let read = |file| fs::read_to_string(e.path().join(file)).unwrap_or_default().trim().to_string();
                // A wireless mouse has a battery too.
                (read("scope") != "Device").then(|| (read("type"), read("online") == "1"))
            })
            .collect();
        Processor {
            driver: cpu("cpufreq/policy0/scaling_driver").unwrap_or_default(),
            governor: cpu("cpufreq/policy0/scaling_governor").unwrap_or_default(),
            preference: cpu("cpufreq/policy0/energy_performance_preference"),
            turbo_off: cpu("intel_pstate/no_turbo").as_deref() == Some("1")
                || cpu("cpufreq/boost").as_deref() == Some("0"),
            on_battery: supplies.iter().any(|(kind, _)| kind == "Battery")
                && !supplies.iter().any(|(kind, online)| kind != "Battery" && *online),
            has_modes: root.join("usr/bin/powerprofilesctl").exists(),
        }
    }

    fn suggest(&self, list: &mut Vec<Suggestion>) {
        let mut add = |id, kind, title: &str, setting: &str, now: &str, suggested: &str, why, try_it: &str| {
            list.push(Suggestion {
                id, kind, title: title.into(), setting: setting.into(), now: now.into(),
                suggested: suggested.into(), why, try_it: Some(try_it.into()), keep_it: None,
            })
        };
        // On these two it only means that the hardware picks the speed.
        let picks_itself = self.preference.is_some() || self.driver == "intel_pstate";
        if self.governor == "powersave" && !picks_itself {
            add("governor", Kind::Likely, "Let the processor speed up", "scaling_governor", "powersave", "schedutil",
                "With this driver, powersave holds the processor at its lowest speed whatever \
                 there is to do. schedutil follows the work.",
                "echo schedutil | sudo tee /sys/devices/system/cpu/cpufreq/policy*/scaling_governor");
        }
        if self.turbo_off {
            let file = if self.driver == "intel_pstate" { "echo 0 | sudo tee /sys/devices/system/cpu/intel_pstate/no_turbo" }
                else { "echo 1 | sudo tee /sys/devices/system/cpu/cpufreq/boost" };
            add("turbo", Kind::Try, "Allow turbo speeds", "turbo", "off", "on",
                "Short bursts, such as opening a program, then run well above the base speed. It \
                 makes more heat, so leave it off if someone turned it off for that.", file);
        }
        if !self.on_battery && self.preference.as_deref() == Some("power") {
            let how = if self.has_modes { "powerprofilesctl set balanced" }
                else { "echo balance_performance | sudo tee /sys/devices/system/cpu/cpufreq/policy*/energy_performance_preference" };
            add("power-mode", Kind::Choice, "Save power while plugged in?", "power mode", "power-saver", "balanced",
                "On a 12-core laptop, drawing a window took about 9 ms in power-saver mode, 6 in \
                 balanced and 4 in performance mode. Faster modes use more power and may run the \
                 fan.", how);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Swap {
    name: String,
    size: u64,
    used: u64,
    zram: Option<Zram>,
}

#[derive(Debug, Clone, Serialize)]
struct Zram {
    algorithm: String,
    has_lz4: bool,
    /// How many times smaller its contents became. Nothing if it is nearly empty.
    ratio: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// Sound for nearly every machine like this one.
    Likely,
    /// Helps some machines and hurts others.
    Try,
    /// A matter of taste, not speed.
    Choice,
}

#[derive(Debug, Clone, Serialize)]
pub struct Suggestion {
    id: &'static str,
    kind: Kind,
    title: String,
    setting: String,
    now: String,
    suggested: String,
    why: &'static str,
    /// A command that sets it until the next restart, where one is enough.
    try_it: Option<String>,
    /// A command that sets it for good.
    keep_it: Option<String>,
}

impl Machine {
    pub fn read(root: &Path) -> Result<Machine> {
        let read = |path: &str| fs::read_to_string(root.join(path)).map(|t| t.trim().to_string());
        let number = |path: &str| read(path).ok().and_then(|t| t.parse::<u64>().ok());
        let ram = read("proc/meminfo")
            .context("reading /proc/meminfo")?
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())
            .context("no MemTotal in /proc/meminfo")?
            * 1024;

        let swaps = read("proc/swaps").unwrap_or_default();
        let swaps = swaps.lines().skip(1).filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?.trim_start_matches("/dev/").to_string();
            let size = words.nth(1)?.parse::<u64>().ok()? * 1024;
            let used = words.next()?.parse::<u64>().ok()? * 1024;
            let zram = name.starts_with("zram").then(|| {
                let file = |f: &str| read(&format!("sys/block/{name}/{f}")).unwrap_or_default();
                let algorithms = file("comp_algorithm");
                let stat: Vec<f64> =
                    file("mm_stat").split_whitespace().take(2).filter_map(|n| n.parse().ok()).collect();
                Zram {
                    algorithm: algorithms
                        .split_whitespace()
                        .find_map(|a| a.strip_prefix('[')?.strip_suffix(']'))
                        .unwrap_or("unknown")
                        .into(),
                    has_lz4: algorithms.split_whitespace().any(|a| a == "lz4"),
                    ratio: match stat[..] {
                        // Below this, a few odd pages decide it.
                        [original, stored] if original > 64e6 && stored > 0.0 => {
                            Some(original / stored)
                        }
                        _ => None,
                    },
                }
            });
            Some(Swap { name, size, used, zram })
        });

        let mounts = read("proc/mounts").unwrap_or_default();
        let (system_disk, options) = mounts
            .lines()
            .find_map(|l| {
                let words: Vec<&str> = l.split_whitespace().collect();
                (*words.get(1)? == "/").then(|| (words[0].to_string(), words.get(3).unwrap_or(&"").to_string()))
            })
            .unzip();
        let trims_itself = options.is_some_and(|o| o.split(',').any(|o| o.starts_with("discard")));
        let trimmed = trims_itself
            || ["etc/systemd/system", "usr/lib/systemd/system", "lib/systemd/system"]
                .iter()
                .any(|dir| root.join(dir).join("timers.target.wants/fstrim.timer").symlink_metadata().is_ok());
        Ok(Machine {
            ram,
            swaps: swaps.collect(),
            zswap: read("sys/module/zswap/parameters/enabled").is_ok_and(|v| v == "Y"),
            swappiness: number("proc/sys/vm/swappiness").unwrap_or(60),
            dirty_limit: match number("proc/sys/vm/dirty_bytes") {
                Some(bytes) if bytes > 0 => bytes,
                _ => ram / 100 * number("proc/sys/vm/dirty_ratio").unwrap_or(20),
            },
            disks_capped: disks_capped(root),
            // Without systemd there is no telling what else might do it.
            untrimmed: !trimmed
                && root.join("run/systemd/system").exists()
                && system_disk.as_deref().is_some_and(|d| wants_trimming(root, d)),
            slow_disk: system_disk.is_some_and(|d| is_slow(root, &d)),
            thrash_guard: number("sys/kernel/mm/lru_gen/min_ttl_ms"),
            processor: Processor::read(root),
        })
    }

    pub fn suggest(&self) -> Vec<Suggestion> {
        let mut list = Vec::new();
        let zram = self.swaps.iter().find_map(|s| Some((s, s.zram.as_ref()?)));
        // The same as Fedora, which has shipped it to everyone since 2020.
        let zram_size = self.ram.min(8 * GIB);
        let mut add = |id, kind, title: &str, setting: &str, now: String, suggested: String, why, try_it| {
            list.push(Suggestion {
                id, kind, title: title.into(), setting: setting.into(), now, suggested, why, try_it, keep_it: None,
            })
        };
        let Some((swap, zram)) = zram else {
            let (now, why) = if self.swaps.is_empty() {
                ("no swap", "With no swap, the only ways to make room are dropping files that are in \
                  use and killing programs. zram compresses idle memory instead, usually to a \
                  third or less.")
            } else {
                ("swap on disk only", "zram compresses idle memory instead of writing it to the \
                  disk, and reading it back is far faster. Keep the disk swap behind it, at a \
                  lower priority.")
            };
            add("zram", Kind::Likely, "Swap to compressed memory", "zram device",
                now.into(), format!("{} with zstd", crate::bytes(zram_size)), why, None);
            self.common(&mut list);
            return list;
        };

        if self.zswap {
            add("zswap", Kind::Likely, "Stop compressing twice", "zswap", "on".into(), "off".into(),
                "zswap compresses pages on their way to swap. Here swap is zram, which compresses \
                 them itself, so zswap adds work and holds memory for nothing. In a small test \
                 machine with full memory, turning it off made memory access 28% quicker.",
                Some("echo N | sudo tee /sys/module/zswap/parameters/enabled".into()));
        }
        // Not suggested: vm.page-cluster=0, often advised for zram. tests/vm/swap.sh finds no
        // difference.
        if self.ram <= SMALL && swap.size < zram_size / 10 * 9 {
            add("zram-size", Kind::Likely, "Let zram hold more", "zram size",
                crate::bytes(swap.size), crate::bytes(zram_size),
                "The size counts memory before it is compressed. It takes up room only as it \
                 fills, so a small limit mostly means running out sooner.", None);
        }
        if self.swappiness < 150 {
            add("swappiness", Kind::Try, "Swap sooner, and keep more files in memory",
                "vm.swappiness", self.swappiness.to_string(), "150".into(),
                "Above 100, the kernel prefers swapping idle programs to dropping files. With \
                 zram that is often the cheaper of the two, since files must be read from the \
                 disk again.", Some("sudo sysctl vm.swappiness=150".into()));
        }
        if zram.algorithm == "zstd" && zram.has_lz4 {
            add("zram-lz4", Kind::Try, "Compress faster, but less", "zram algorithm",
                "zstd".into(), "lz4".into(),
                "lz4 takes much less CPU time for each page, but fits less in the same memory. \
                 It can suit a slow processor, and hurt when memory is very short.", None);
        }
        self.common(&mut list);
        list
    }

    /// Suggestions that do not depend on the kind of swap.
    fn common(&self, list: &mut Vec<Suggestion>) {
        self.processor.suggest(list);
        if !self.disks_capped {
            // Sticks come and go, so this is of use to everyone, but not as often.
            let (kind, title) = match self.slow_disk {
                true => (Kind::Likely, "Write to slow disks sooner"),
                false => (Kind::Try, "Write to USB sticks and other slow disks sooner"),
            };
            list.push(Suggestion {
                id: "slow-disks",
                kind,
                title: title.into(),
                setting: "unwritten data for each slow disk".into(),
                now: format!("up to {}", crate::bytes(self.dirty_limit)),
                suggested: "32 MiB, or 16 for sticks".into(),
                why: "In a test, saving a small file during a large copy took 3.2 seconds, and 0.5 \
                      with this. The copy took no longer. A copy to a stick said it was done after \
                      0.1 of its 12.6 seconds, and after 11 with this. Run the command in whittle's \
                      folder. It counts for disks that appear after it.",
                try_it: None,
                keep_it: Some("sudo install -Dm644 -t /etc/udev/rules.d systemd/90-whittle-slow-disks.rules".into()),
            });
        }
        if self.untrimmed {
            list.push(Suggestion {
                id: "trim",
                kind: Kind::Likely,
                title: "Tell the SSD which space is free".into(),
                setting: "fstrim.timer".into(),
                now: "off".into(),
                suggested: "once a week".into(),
                why: "An SSD that never hears which files are gone keeps moving their contents \
                      about, which can slow down writing and wears it. Ubuntu and Fedora do this \
                      for everyone. It has not been measured here.",
                try_it: None,
                keep_it: Some("sudo systemctl enable --now fstrim.timer".into()),
            });
        }
        if let Some(guard) = self.thrash_guard {
            if guard > 0 || self.ram <= SMALL {
                list.push(Suggestion {
                    id: "thrash-guard",
                    kind: Kind::Choice,
                    title: "When memory is hopelessly short, freeze or close something?".into(),
                    setting: "/sys/kernel/mm/lru_gen/min_ttl_ms".into(),
                    now: if guard > 0 { format!("{guard}, closes a program") } else { "0, freezes".into() },
                    suggested: "your choice".into(),
                    why: "At 0 the whole machine can crawl for minutes. At 1000 the kernel closes a \
                          program once a second's worth of recent use no longer fits, which can \
                          lose unsaved work.",
                    try_it: Some("echo 1000 | sudo tee /sys/kernel/mm/lru_gen/min_ttl_ms".into()),
                    keep_it: None,
                });
            }
        }
    }
}

/// Print it all. `short` is the share of time some program waited for memory on a
/// typical recorded day, if any are recorded.
pub fn show(machine: &Machine, history: &crate::history::History) {
    let short = history.memory_waits();
    let p = &machine.processor;
    if !p.governor.is_empty() {
        let set = p.preference.as_ref().unwrap_or(&p.governor);
        let turbo = if p.turbo_off { ", no turbo" } else { "" };
        say!("Speed    {}, set to {set}{turbo}, on {}", p.driver, if p.on_battery { "battery" } else { "mains power" });
    }
    say!("Memory   {}", crate::bytes(machine.ram));
    if machine.swaps.is_empty() {
        say!("Swap     none");
    }
    for s in &machine.swaps {
        let kind = match &s.zram {
            Some(z) => match z.ratio {
                Some(ratio) => format!("compressed with {}, {ratio:.1} times smaller", z.algorithm),
                None => format!("compressed with {}", z.algorithm),
            },
            None => "on disk".into(),
        };
        say!("Swap     {}: {}, {} used, {kind}", s.name, crate::bytes(s.size), crate::bytes(s.used));
    }
    if let Some(short) = short {
        say!("Waiting  {:.1}% of the time on a typical day, some program waited for memory", short * 100.0);
        if short < 0.02 && machine.ram > SMALL {
            say!("\nMemory is rarely short here, so expect little from the memory settings.");
        }
    }

    let list = machine.suggest();
    for (kind, heading) in [
        (Kind::Likely, "Likely to help"),
        (Kind::Try, "Worth a try: helps some machines, hurts others"),
        (Kind::Choice, "Up to you"),
    ] {
        let mut some = list.iter().filter(|s| s.kind == kind).peekable();
        if some.peek().is_some() {
            say!("\n{heading}");
        }
        for s in some {
            say!("\n  {}", s.title);
            say!("    {}: {} -> {}", s.setting, s.now, s.suggested);
            for line in wrap(s.why, 76) {
                say!("    {line}");
            }
            if let Some(command) = &s.try_it {
                say!("    Until the next restart:  {command}");
            }
            if let Some(command) = &s.keep_it {
                say!("    For good:  {command}");
            }
        }
    }
    if list.is_empty() {
        say!("\nNothing to suggest.");
    }
    say!("\nNothing has been changed.");
}

/// Hard disks say so. eMMC and SD cards do not, but have names of their own.
fn is_slow(root: &Path, device: &str) -> bool {
    let device = root.join(device.trim_start_matches('/'));
    // /dev/mapper names are links to the real device.
    let device = fs::canonicalize(&device).unwrap_or(device);
    let Some(name) = device.file_name().and_then(|n| n.to_str()) else { return false };
    if name.starts_with("mmcblk") {
        return true;
    }
    // A partition has no queue of its own; the disk it is on does.
    let Ok(dir) = fs::canonicalize(root.join("sys/class/block").join(name)) else { return false };
    queue(&dir, "rotational").is_some_and(|r| r == "1")
}

/// A setting of a disk, or of the disk that a partition is on.
fn queue(dir: &Path, setting: &str) -> Option<String> {
    let text = dir.ancestors().take(2).find_map(|d| fs::read_to_string(d.join("queue").join(setting)).ok())?;
    Some(text.trim().to_string())
}

/// Encrypted disks only pass it on if they were told to, and say so here.
fn wants_trimming(root: &Path, device: &str) -> bool {
    let device = root.join(device.trim_start_matches('/'));
    let device = fs::canonicalize(&device).unwrap_or(device);
    let Some(name) = device.file_name() else { return false };
    let Ok(dir) = fs::canonicalize(root.join("sys/class/block").join(name)) else { return false };
    queue(&dir, "rotational").is_some_and(|r| r == "0")
        && queue(&dir, "discard_max_bytes").and_then(|n| n.parse::<u64>().ok()).is_some_and(|n| n > 0)
}

fn disks_capped(root: &Path) -> bool {
    ["etc/udev/rules.d", "run/udev/rules.d", "usr/lib/udev/rules.d", "lib/udev/rules.d"]
        .iter()
        .filter_map(|dir| fs::read_dir(root.join(dir)).ok())
        .flatten()
        .flatten()
        .filter_map(|file| fs::read_to_string(file.path()).ok())
        .any(|rules| rules.lines().any(|l| !l.trim_start().starts_with('#') && l.contains("bdi/max_bytes")))
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("never empty");
        if line.is_empty() {
            line.push_str(word);
        } else if line.len() + 1 + word.len() <= width {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(word.into());
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(ram_gib: u64, swaps: Vec<Swap>) -> Machine {
        Machine {
            ram: ram_gib * GIB,
            swaps,
            zswap: false,
            swappiness: 60,
            dirty_limit: ram_gib * GIB / 5,
            slow_disk: false,
            disks_capped: true,
            untrimmed: false,
            thrash_guard: Some(0),
            processor: Processor::default(),
        }
    }

    fn zram(gib: u64) -> Swap {
        let zram = Zram { algorithm: "zstd".into(), has_lz4: true, ratio: None };
        Swap { name: "zram0".into(), size: gib * GIB, used: 0, zram: Some(zram) }
    }

    fn ids(m: &Machine) -> Vec<&'static str> {
        m.suggest().iter().map(|s| s.id).collect()
    }

    #[test]
    fn a_small_machine_on_a_hard_disk() {
        let disk = Swap { name: "sda2".into(), size: 4 * GIB, used: 0, zram: None };
        let slow = Machine { slow_disk: true, disks_capped: false, ..machine(4, vec![disk]) };
        // zswap makes sense in front of a disk, so it is not questioned.
        assert_eq!(ids(&Machine { zswap: true, ..slow }), ["zram", "slow-disks", "thrash-guard"]);
        assert_eq!(ids(&machine(4, vec![])), ["zram", "thrash-guard"]);
    }

    #[test]
    fn disks() {
        let m = Machine { untrimmed: true, disks_capped: false, ..machine(4, vec![]) };
        let list = m.suggest();
        let kind = |id| list.iter().find(|s| s.id == id).unwrap().kind;
        assert!(kind("trim") == Kind::Likely && kind("slow-disks") == Kind::Try);
    }

    #[test]
    fn a_small_machine_with_zram() {
        let m = machine(4, vec![zram(2)]);
        assert_eq!(ids(&m), ["zram-size", "swappiness", "zram-lz4", "thrash-guard"]);
        let zswap = Machine { zswap: true, ..m };
        assert_eq!(ids(&zswap)[0], "zswap");
    }

    #[test]
    fn a_large_tuned_machine_is_left_alone() {
        let mut swap = zram(8);
        swap.zram.as_mut().unwrap().algorithm = "lz4".into();
        let m = Machine { swappiness: 180, ..machine(32, vec![swap]) };
        assert_eq!(ids(&m), [""; 0]);
    }

    #[test]
    fn processor_settings() {
        let ids = |p: Processor| {
            let mut list = vec![];
            p.suggest(&mut list);
            list.iter().map(|s| s.id).collect::<Vec<_>>()
        };
        let old = Processor { driver: "acpi-cpufreq".into(), governor: "powersave".into(), ..Default::default() };
        assert_eq!(ids(Processor { turbo_off: true, ..old.clone() }), ["governor", "turbo"]);
        let new = Processor { driver: "intel_pstate".into(), preference: Some("power".into()), ..old };
        assert_eq!(ids(new.clone()), ["power-mode"]);
        assert_eq!(ids(Processor { on_battery: true, ..new }), [""; 0]);
    }

    #[test]
    fn wraps_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
    }
}
