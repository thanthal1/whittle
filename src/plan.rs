//! Decides which modules this machine needs, and why. Works only on what it is
//! given and changes nothing, so a plan can be replayed against the past.

use crate::catalog::{glob, normalize, Catalog};
use crate::config::Config;
use crate::history::History;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Keep {
    /// Named in the user's config.
    Config,
    /// Seen loaded.
    Used,
    /// Drives a device this machine has.
    Hardware(String),
    /// On the built-in list of things not to risk.
    Protected(String),
    /// Needed by another module that is kept.
    Needed(String),
}

/// What should happen if a blocked module is asked for after all.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Restore {
    /// It drives hardware, so someone plugged something in. Load it.
    Auto,
    /// Software asked by name, which an attacker can do too. Ask first.
    Ask,
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub release: String,
    pub keep: BTreeMap<String, Keep>,
    pub block: BTreeMap<String, Restore>,
}

#[derive(Deserialize)]
struct Protected {
    group: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    why: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    names: Vec<String>,
}

fn protected() -> Vec<Group> {
    let list: Protected = toml::from_str(include_str!("../data/protected.toml"))
        .expect("data/protected.toml is checked by a test");
    list.group
}

pub fn make(cat: &Catalog, history: &History, config: &Config) -> Plan {
    let listed = |list: &[String], name: &str| list.iter().any(|p| glob(&normalize(p), name));
    let mut keep: BTreeMap<String, Keep> = BTreeMap::new();

    // Strongest reason first: `entry` keeps whichever arrives before the others.
    for name in cat.modules.keys().filter(|n| listed(&config.keep, n)) {
        keep.insert(name.clone(), Keep::Config);
    }
    let wanted = |name: &str| cat.modules.contains_key(name) && !listed(&config.block, name);
    for name in history.modules.keys().filter(|n| wanted(n)) {
        keep.entry(name.clone()).or_insert(Keep::Used);
    }
    for id in history.hardware.keys() {
        for name in cat.resolve(id).into_iter().filter(|n| wanted(n)) {
            keep.entry(name).or_insert_with(|| Keep::Hardware(id.clone()));
        }
    }
    for group in protected() {
        for (name, module) in cat.modules.iter().filter(|(n, _)| wanted(n)) {
            if group.paths.iter().any(|p| module.path.starts_with(p))
                || listed(&group.names, name)
            {
                keep.entry(name.clone()).or_insert_with(|| Keep::Protected(group.why.clone()));
            }
        }
    }

    // Everything those need, and everything that needs in turn. The user's block
    // list does not apply here: blocking a dependency breaks what was kept.
    let mut queue: VecDeque<String> = keep.keys().cloned().collect();
    while let Some(name) = queue.pop_front() {
        let Some(module) = cat.modules.get(&name) else { continue };
        for dep in module.deps.iter().chain(&module.soft_deps) {
            if cat.modules.contains_key(dep) && !keep.contains_key(dep) {
                keep.insert(dep.clone(), Keep::Needed(name.clone()));
                queue.push_back(dep.clone());
            }
        }
    }

    let block = cat
        .modules
        .iter()
        .filter(|(name, _)| !keep.contains_key(*name))
        .map(|(name, m)| (name.clone(), if m.hardware { Restore::Auto } else { Restore::Ask }))
        .collect();
    Plan { release: cat.release.clone(), keep, block }
}

/// Modules that a plan made at the end of `day` would have blocked, and that
/// were then used. This is what pruning on that day would have run into.
pub fn missed(cat: &Catalog, history: &History, config: &Config, day: u64) -> Plan {
    let mut plan = make(cat, &history.until(day), config);
    plan.block.retain(|name, _| {
        history.modules.get(name).is_some_and(|s| s.last / crate::history::DAY > day)
    });
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_list_is_valid() {
        for g in protected() {
            assert!(!g.paths.is_empty() || !g.names.is_empty(), "{} is empty", g.why);
            assert!(g.paths.iter().all(|p| p.starts_with("kernel/") && p.ends_with('/')));
        }
    }
}
