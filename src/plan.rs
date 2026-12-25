//! Decides which modules this machine needs, and why. Works only on what it is
//! given and changes nothing, so a plan can be replayed against the past.

use crate::catalog::{glob, normalize, Catalog, Module};
use crate::config::{Config, Level};
use crate::history::History;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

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

/// Who could have an unused module loaded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Someone who plugs something in.
    Hardware,
    /// Any program, by asking for what it provides.
    Software,
    /// Only a driver that needs it, for hardware that is not here.
    Driver,
}

#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub release: String,
    pub keep: BTreeMap<String, Keep>,
    pub block: BTreeMap<String, Reach>,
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
    // Built for this machine or added by a package, so somebody wanted it.
    for (name, _) in cat.modules.iter().filter(|(n, m)| wanted(n) && !m.path.starts_with("kernel/")) {
        keep.entry(name.clone()).or_insert_with(|| Keep::Protected("installed separately".into()));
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
        .map(|(name, m)| (name.clone(), reach(m)))
        .collect();
    Plan { release: cat.release.clone(), keep, block }
}

fn reach(module: &Module) -> Reach {
    let of_drivers = ["kernel/drivers/", "kernel/sound/"].iter().any(|p| module.path.starts_with(p));
    match module {
        m if m.hardware => Reach::Hardware,
        m if of_drivers && !m.software => Reach::Driver,
        _ => Reach::Software,
    }
}

/// What to refuse at this level.
pub fn refused(cat: &Catalog, plan: &Plan, level: Level) -> BTreeSet<String> {
    let chosen = |name: &String| match level {
        Level::All => plan.block.contains_key(name),
        Level::Software => plan.block.get(name) == Some(&Reach::Software),
    };
    // Refusing something that a driver needs would refuse the driver as well.
    let mut open: BTreeSet<String> = cat.modules.keys().filter(|name| !chosen(name)).cloned().collect();
    cat.add_needed(&mut open);
    cat.modules.keys().filter(|name| !open.contains(*name)).cloned().collect()
}

/// Modules that would have been refused from the end of `day` on, and that were then used.
pub fn missed(cat: &Catalog, history: &History, config: &Config, level: Level, day: u64) -> BTreeSet<String> {
    let mut refused = refused(cat, &make(cat, &history.until(day), config), level);
    refused.retain(|name| history.modules.get(name).is_some_and(|s| s.last / crate::history::DAY > day));
    refused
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
