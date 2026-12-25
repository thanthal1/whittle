//! One look at the running machine. Everything comes from world-readable files
//! in /proc and /sys, so recording needs no privileges.

use crate::catalog::normalize;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub time: u64,
    pub boot_id: String,
    pub release: String,
    pub uptime: u64,
    /// Loaded modules and the memory each holds, in bytes.
    pub modules: Vec<(String, u64)>,
    /// Hardware IDs of every device present.
    pub hardware: BTreeSet<String>,
    pub stalls: Stalls,
    pub mem_available_kb: u64,
    pub swap_used_kb: u64,
    /// Milliseconds since boot in which heat slowed each core.
    pub heat: BTreeMap<usize, u64>,
}

/// Microseconds since boot in which some task was held up, from /proc/pressure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Stalls {
    pub cpu: u64,
    pub memory: u64,
    pub io: u64,
}

impl Sample {
    pub fn take(root: &Path) -> Result<Sample> {
        let read = |p: &str| {
            fs::read_to_string(root.join(p)).with_context(|| format!("reading /{p}"))
        };
        let meminfo = read("proc/meminfo")?;
        let mem = |key: &str| {
            meminfo
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
        };
        // A kernel built without PSI has no such files; count that as no stalls.
        let stall = |kind: &str| {
            read(&format!("proc/pressure/{kind}")).ok().and_then(|t| some_total(&t)).unwrap_or(0)
        };
        let mut hardware = BTreeSet::new();
        find_modaliases(&root.join("sys/devices"), &mut hardware);

        Ok(Sample {
            time: now()?,
            boot_id: read("proc/sys/kernel/random/boot_id")?.trim().into(),
            release: release(root)?,
            uptime: read("proc/uptime")?
                .split('.')
                .next()
                .and_then(|s| s.parse().ok())
                .context("unexpected contents in /proc/uptime")?,
            modules: read("proc/modules")?.lines().filter_map(parse_module).collect(),
            hardware,
            stalls: Stalls { cpu: stall("cpu"), memory: stall("memory"), io: stall("io") },
            mem_available_kb: mem("MemAvailable"),
            swap_used_kb: mem("SwapTotal").saturating_sub(mem("SwapFree")),
            heat: crate::cores::read(root).iter().map(|c| (c.id(), c.heat)).collect(),
        })
    }
}

/// Seconds since 1970.
pub fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

/// The running kernel's release, as `uname -r` prints it.
pub fn release(root: &Path) -> Result<String> {
    let text = fs::read_to_string(root.join("proc/sys/kernel/osrelease"))
        .context("reading /proc/sys/kernel/osrelease")?;
    Ok(text.trim().into())
}

fn parse_module(line: &str) -> Option<(String, u64)> {
    let mut words = line.split_whitespace();
    Some((normalize(words.next()?), words.next()?.parse().ok()?))
}

fn some_total(text: &str) -> Option<u64> {
    text.lines().find(|l| l.starts_with("some"))?.rsplit_once("total=")?.1.trim().parse().ok()
}

/// Collect every `modalias` below `dir`. Devices can vanish while we look, so
/// anything unreadable is skipped.
fn find_modaliases(dir: &Path, found: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        // Not followed through symlinks: sysfs links loop back on themselves.
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            find_modaliases(&entry.path(), found);
        } else if entry.file_name() == "modalias" {
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if !text.trim().is_empty() {
                    found.insert(text.trim().into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_files() {
        assert_eq!(
            parse_module("snd-hda 90112 1 isofs, Live 0x0"),
            Some(("snd_hda".into(), 90112))
        );
        let psi = "some avg10=1.71 avg60=0.95 avg300=0.43 total=19614233\nfull avg10=0 total=5\n";
        assert_eq!(some_total(psi), Some(19614233));
    }
}
