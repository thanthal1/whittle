//! The user's own say: modules to keep or block whatever whittle has learned.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// What any program could have loaded by asking for it. New hardware still works.
    Software,
    /// Drivers for hardware that was never seen here too.
    All,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Always keep these. Names may use * and ?.
    pub keep: Vec<String>,
    /// Propose blocking these even if they were used. A module that something
    /// kept depends on stays anyway.
    pub block: Vec<String>,
    /// How much `whittle harden on` blocks. Without this it blocks nothing.
    pub harden: Option<Level>,
    /// Minutes until `whittle focus` puts away the memory of a program you left, while
    /// memory is short. 0 for never.
    pub put_away_after: u64,
    /// When `whittle focus` gives the program in use a core to itself.
    pub own_core: crate::focus::OwnCore,
    /// Days of use to record before a plan counts as ready.
    pub learn_days: usize,
    /// Of those, how many must pass at the end with no new module.
    pub quiet_days: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config { keep: vec![], block: vec![], harden: None, put_away_after: 5, own_core: Default::default(), learn_days: 14, quiet_days: 5 }
    }
}

impl Config {
    /// A missing file means the defaults, unless the user named it.
    pub fn load(path: &Path, named: bool) -> Result<Config> {
        match fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("reading {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}
