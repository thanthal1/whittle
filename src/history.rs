//! What the machine has been seen using, kept as one small file. It stores
//! when each thing was first and last seen, not every sample, so it stays small
//! however long whittle runs.

use crate::sample::{Sample, Stalls};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

pub const DAY: u64 = 86_400;
const VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct History {
    version: u32,
    pub modules: BTreeMap<String, Seen>,
    pub hardware: BTreeMap<String, Seen>,
    /// By day since 1970, in UTC.
    pub days: BTreeMap<u64, Day>,
    last: Option<Last>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub first: u64,
    pub last: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Day {
    pub samples: u32,
    /// Seconds of running time the stalls below were counted over.
    pub covered: u64,
    pub stalls: Stalls,
    pub min_available_kb: u64,
    pub max_swap_kb: u64,
    /// By the first processor in each core.
    #[serde(default)]
    pub cores: BTreeMap<usize, CoreDay>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CoreDay {
    /// Milliseconds slowed by heat.
    pub heat: u64,
    /// Against the fastest, if they were timed that day.
    pub speed: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Last {
    boot_id: String,
    uptime: u64,
    stalls: Stalls,
    #[serde(default)]
    heat: BTreeMap<usize, u64>,
}

impl History {
    pub fn load(dir: &Path) -> Result<History> {
        let path = dir.join("history.json");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(History::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let history: History =
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        anyhow::ensure!(
            history.version == VERSION,
            "{} is in format {}, and this whittle reads format {VERSION}",
            path.display(),
            history.version
        );
        Ok(history)
    }

    /// Add a sample to the file in `dir`, creating it if needed.
    pub fn record(dir: &Path, sample: &Sample) -> Result<History> {
        History::update(dir, |history| history.add(sample))
    }

    /// Note how fast each core proved to be.
    pub fn record_speeds(dir: &Path, time: u64, speeds: &BTreeMap<usize, f64>) -> Result<History> {
        History::update(dir, |history| {
            history.version = VERSION;
            let day = history.days.entry(time / DAY).or_default();
            for (core, speed) in speeds {
                day.cores.entry(*core).or_default().speed = Some(*speed);
            }
        })
    }

    fn update(dir: &Path, change: impl FnOnce(&mut History)) -> Result<History> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Two recorders at once would lose one another's samples.
        let lock = File::create(dir.join("lock"))?;
        lock.lock()?;
        let mut history = History::load(dir)?;
        change(&mut history);
        // Replaced in one step, so a crash leaves the old file and not half of one.
        let tmp = dir.join("history.json.new");
        let mut file = File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(&history)?)?;
        file.sync_all()?;
        fs::rename(&tmp, dir.join("history.json"))?;
        Ok(history)
    }

    pub fn add(&mut self, s: &Sample) {
        self.version = VERSION;
        for (name, _) in &s.modules {
            see(&mut self.modules, name, s.time);
        }
        for id in &s.hardware {
            see(&mut self.hardware, id, s.time);
        }

        // The counters run from boot, so take what was added since the last look.
        let (stalls, covered) = match &self.last {
            Some(l) if l.boot_id == s.boot_id => (
                Stalls {
                    cpu: s.stalls.cpu.saturating_sub(l.stalls.cpu),
                    memory: s.stalls.memory.saturating_sub(l.stalls.memory),
                    io: s.stalls.io.saturating_sub(l.stalls.io),
                },
                s.uptime.saturating_sub(l.uptime),
            ),
            _ => (s.stalls, s.uptime),
        };
        let day = self.days.entry(s.time / DAY).or_default();
        day.min_available_kb = match day.samples {
            0 => s.mem_available_kb,
            _ => day.min_available_kb.min(s.mem_available_kb),
        };
        day.max_swap_kb = day.max_swap_kb.max(s.swap_used_kb);
        day.samples += 1;
        day.covered += covered;
        day.stalls.cpu += stalls.cpu;
        day.stalls.memory += stalls.memory;
        day.stalls.io += stalls.io;
        for (core, heat) in &s.heat {
            let earlier = match &self.last {
                Some(l) if l.boot_id == s.boot_id => l.heat.get(core).copied().unwrap_or(0),
                _ => 0,
            };
            day.cores.entry(*core).or_default().heat += heat.saturating_sub(earlier);
        }
        self.last = Some(Last {
            boot_id: s.boot_id.clone(),
            uptime: s.uptime,
            stalls: s.stalls,
            heat: s.heat.clone(),
        });
    }

    /// Whether enough was recorded to go by.
    pub fn ready(&self, config: &crate::config::Config) -> bool {
        self.days.len() >= config.learn_days && self.quiet_days() >= config.quiet_days
    }

    /// The history as it stood at the end of `day`.
    pub fn until(&self, day: u64) -> History {
        let known = |m: &BTreeMap<String, Seen>| {
            m.iter()
                .filter(|(_, s)| s.first / DAY <= day)
                .map(|(k, s)| (k.clone(), *s))
                .collect()
        };
        History {
            version: self.version,
            modules: known(&self.modules),
            hardware: known(&self.hardware),
            days: self.days.range(..=day).map(|(d, v)| (*d, v.clone())).collect(),
            last: None,
        }
    }

    /// Each core's speed on the middle one of the days they were timed.
    pub fn core_speeds(&self) -> BTreeMap<usize, f64> {
        let mut all: BTreeMap<usize, Vec<f64>> = BTreeMap::new();
        for (core, day) in self.days.values().flat_map(|d| &d.cores) {
            all.entry(*core).or_default().extend(day.speed);
        }
        all.into_iter()
            .filter(|(_, speeds)| !speeds.is_empty())
            .map(|(core, mut speeds)| {
                speeds.sort_by(f64::total_cmp);
                (core, speeds[speeds.len() / 2])
            })
            .collect()
    }

    /// Milliseconds that heat slowed each core, over all recorded days.
    pub fn core_heat(&self) -> BTreeMap<usize, u64> {
        let mut all = BTreeMap::new();
        for (core, day) in self.days.values().flat_map(|d| &d.cores) {
            *all.entry(*core).or_insert(0) += day.heat;
        }
        all
    }

    /// The share of time some program waited for memory, on the middle one of all days.
    /// A day of heavy benchmarks or one bad afternoon should not decide it.
    pub fn memory_waits(&self) -> Option<f64> {
        let mut days: Vec<f64> = self
            .days
            .values()
            .filter(|d| d.covered > 0)
            .map(|d| d.stalls.memory as f64 / 1e6 / d.covered as f64)
            .collect();
        days.sort_by(f64::total_cmp);
        // The lower middle of an even number.
        days.get(days.len().saturating_sub(1) / 2).copied()
    }

    /// How many recorded days have passed since a new module last appeared.
    pub fn quiet_days(&self) -> usize {
        match self.modules.values().map(|s| s.first / DAY).max() {
            Some(newest) => self.days.range(newest + 1..).count(),
            None => 0,
        }
    }
}

fn see(map: &mut BTreeMap<String, Seen>, key: &str, time: u64) {
    map.entry(key.into())
        .and_modify(|s| s.last = s.last.max(time))
        .or_insert(Seen { first: time, last: time });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(time: u64, boot: &str, uptime: u64, memory: u64, modules: &[&str]) -> Sample {
        Sample {
            time,
            boot_id: boot.into(),
            uptime,
            stalls: Stalls { memory, ..Default::default() },
            modules: modules.iter().map(|m| (m.to_string(), 1)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn counts_stalls_once_across_samples_and_boots() {
        let mut h = History::default();
        h.add(&sample(DAY, "a", 100, 50, &[]));
        h.add(&sample(DAY + 60, "a", 160, 70, &[]));
        h.add(&sample(DAY + 900, "b", 30, 5, &[]));
        let day = &h.days[&1];
        assert_eq!((day.samples, day.covered, day.stalls.memory), (3, 190, 75));
    }

    #[test]
    fn follows_each_core() {
        let mut h = History::default();
        let with = |time, boot, heat| Sample { heat: BTreeMap::from([(0, heat)]), ..sample(time, boot, 1, 0, &[]) };
        h.add(&with(DAY, "a", 100));
        h.add(&with(2 * DAY, "a", 150));
        h.add(&with(2 * DAY + 60, "b", 7));
        assert_eq!((h.days[&1].cores[&0].heat, h.days[&2].cores[&0].heat), (100, 57));
        assert_eq!(h.core_heat()[&0], 157);
        assert!(h.core_speeds().is_empty());
        for (day, speed) in [(1, 0.9), (2, 1.0), (3, 0.95)] {
            h.days.entry(day).or_default().cores.entry(0).or_default().speed = Some(speed);
        }
        assert_eq!(h.core_speeds()[&0], 0.95);
    }

    #[test]
    fn rewinds_and_counts_quiet_days() {
        let mut h = History::default();
        h.add(&sample(DAY, "a", 1, 0, &["ext4"]));
        h.add(&sample(2 * DAY, "a", 2, 0, &["ext4", "xfs"]));
        h.add(&sample(5 * DAY, "a", 3, 0, &["ext4"]));
        assert_eq!(h.quiet_days(), 1);
        assert_eq!(h.until(1).modules.len(), 1);
        assert_eq!(h.modules["ext4"], Seen { first: DAY, last: 5 * DAY });
    }

    #[test]
    fn refuses_a_damaged_file_instead_of_replacing_it() {
        let dir = std::env::temp_dir().join(format!("whittle-history-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("history.json"), "{ half a fi").unwrap();
        assert!(History::record(&dir, &sample(DAY, "a", 1, 0, &[])).is_err());
        assert_eq!(fs::read_to_string(dir.join("history.json")).unwrap(), "{ half a fi");
        fs::remove_dir_all(&dir).unwrap();
    }
}
