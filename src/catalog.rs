//! What a kernel ships: its modules, what they depend on, and the names and
//! hardware IDs that load them. Read from the files `depmod` writes.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Module {
    /// Path below the release directory, such as `kernel/fs/btrfs/btrfs.ko.zst`.
    pub path: String,
    /// Modules that must be loaded first.
    pub deps: Vec<String>,
    /// Modules it asks for but can load without.
    pub soft_deps: Vec<String>,
    /// Size of the file on disk. Compressed on most distributions.
    pub size: u64,
    /// Whether some hardware ID loads it.
    pub hardware: bool,
    /// Whether it answers to other names, which software can ask for.
    pub software: bool,
}

impl Module {
    /// The part of the kernel it belongs to, such as `drivers/net` or `sound`.
    pub fn area(&self) -> String {
        let rest = self.path.strip_prefix("kernel/").unwrap_or(&self.path);
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [top, sub, _, ..] if *top == "drivers" => format!("{top}/{sub}"),
            [top, _, ..] => top.to_string(),
            _ => "other".into(),
        }
    }
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub release: String,
    pub modules: BTreeMap<String, Module>,
    pub builtin: BTreeSet<String>,
    /// Alias patterns by the bus before the first colon. Patterns with a
    /// wildcard in that part are under the empty string.
    aliases: HashMap<String, Vec<(String, String)>>,
}

impl Catalog {
    pub fn load(root: &Path, release: &str) -> Result<Catalog> {
        let dir = module_dir(root, release)?;
        let read = |name: &str| fs::read_to_string(dir.join(name));

        let mut cat = Catalog { release: release.into(), ..Default::default() };
        let dep = read("modules.dep")
            .with_context(|| format!("reading {}", dir.join("modules.dep").display()))?;
        for line in dep.lines() {
            let Some((path, deps)) = line.split_once(':') else { continue };
            let size = fs::metadata(dir.join(path)).map(|m| m.len()).unwrap_or(0);
            cat.modules.insert(
                name_of(path),
                Module {
                    path: path.into(),
                    deps: deps.split_whitespace().map(name_of).collect(),
                    size,
                    ..Default::default()
                },
            );
        }

        let alias = read("modules.alias")
            .with_context(|| format!("reading {}", dir.join("modules.alias").display()))?;
        for line in alias.lines() {
            // The pattern can hold spaces, so the module is whatever comes last.
            let Some((pattern, module)) =
                line.strip_prefix("alias ").and_then(|l| l.rsplit_once(' '))
            else {
                continue;
            };
            let (pattern, module) = (normalize(pattern), normalize(module));
            let bus = bus_of(&pattern).to_string();
            if let Some(m) = cat.modules.get_mut(&module) {
                match is_hardware(&pattern) {
                    true => m.hardware = true,
                    false => m.software = true,
                }
            }
            cat.aliases.entry(bus).or_default().push((pattern, module));
        }

        // Optional: older or smaller kernels may not have these.
        for line in read("modules.builtin").unwrap_or_default().lines() {
            cat.builtin.insert(name_of(line));
        }
        for file in ["modules.softdep", "modules.weakdep"] {
            for line in read(file).unwrap_or_default().lines() {
                let mut words = line.split_whitespace();
                if !matches!(words.next(), Some("softdep" | "weakdep")) {
                    continue;
                }
                let Some(module) = words.next().map(normalize) else { continue };
                let wanted: Vec<String> = words
                    .filter(|w| !matches!(*w, "pre:" | "post:"))
                    .flat_map(|w| cat.resolve(w))
                    .collect();
                if let Some(m) = cat.modules.get_mut(&module) {
                    m.soft_deps.extend(wanted);
                }
            }
        }
        Ok(cat)
    }

    /// Adds everything that these depend on.
    pub fn add_needed(&self, names: &mut BTreeSet<String>) {
        let mut queue: Vec<String> = names.iter().cloned().collect();
        while let Some(module) = queue.pop().and_then(|name| self.modules.get(&name)) {
            for dep in module.deps.iter().chain(&module.soft_deps) {
                if self.modules.contains_key(dep) && names.insert(dep.clone()) {
                    queue.push(dep.clone());
                }
            }
        }
    }

    /// The modules a name loads: itself, or whatever claims it as an alias.
    pub fn resolve(&self, name: &str) -> Vec<String> {
        let name = normalize(name);
        if self.modules.contains_key(&name) {
            return vec![name];
        }
        let mut found = BTreeSet::new();
        for bus in [bus_of(&name), ""] {
            for (pattern, module) in self.aliases.get(bus).into_iter().flatten() {
                if self.modules.contains_key(module) && glob(pattern, &name) {
                    found.insert(module.clone());
                }
            }
        }
        found.into_iter().collect()
    }
}

/// Where kernels keep their modules. Not every distribution has merged /usr, and the last two
/// are NixOS.
pub const MODULE_DIRS: [&str; 4] = [
    "usr/lib/modules", "lib/modules",
    "run/booted-system/kernel-modules/lib/modules", "run/current-system/kernel-modules/lib/modules",
];

fn module_dir(root: &Path, release: &str) -> Result<PathBuf> {
    MODULE_DIRS
        .iter()
        .map(|d| root.join(d).join(release))
        .find(|d| d.join("modules.dep").exists())
        .with_context(|| {
            format!(
                "no modules found for kernel {release}. If the kernel was just updated, \
                 restart first, or name an installed one with --kernel"
            )
        })
}

/// The part before the first colon, or nothing if that part has a wildcard.
fn bus_of(alias: &str) -> &str {
    match alias.split_once(':') {
        Some((bus, _)) if !bus.contains(['*', '?', '[']) => bus,
        _ => "",
    }
}

/// Aliases with a colon name hardware (`pci:`, `usb:`); the others are requests
/// by software (`net-pf-10`, `fs-xfs`, `crypto-aes`).
fn is_hardware(pattern: &str) -> bool {
    pattern
        .split_once(':')
        .is_some_and(|(bus, _)| !matches!(bus, "devname" | "dsa_tag"))
}

/// `kernel/fs/foo-bar.ko.zst` to `foo_bar`.
fn name_of(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    normalize(file.split(".ko").next().unwrap_or(file))
}

/// The kernel treats - and _ as the same in names, except inside [brackets].
pub fn normalize(name: &str) -> String {
    let mut inside = false;
    name.trim()
        .chars()
        .map(|c| {
            match c {
                '[' => inside = true,
                ']' => inside = false,
                _ => {}
            }
            if c == '-' && !inside { '_' } else { c }
        })
        .collect()
}

/// Shell-style matching with `*`, `?` and `[a-z]`, as in `fnmatch`.
pub fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while j < t.len() {
        if i < p.len() && p[i] == b'*' {
            star = Some((i, j));
            i += 1;
            continue;
        }
        if let Some(next) = match_one(p, i, t[j]) {
            i = next;
            j += 1;
            continue;
        }
        // Let the last star swallow one more character and try again.
        let Some((si, sj)) = star else { return false };
        star = Some((si, sj + 1));
        i = si + 1;
        j = sj + 1;
    }
    p[i..].iter().all(|c| *c == b'*')
}

/// Match one character at `i`, returning where the pattern continues.
fn match_one(p: &[u8], i: usize, c: u8) -> Option<usize> {
    match *p.get(i)? {
        b'?' => Some(i + 1),
        b'[' => {
            let end = i + 1 + p[i + 1..].iter().position(|b| *b == b']')?;
            let (negated, mut set) = match p[i + 1..end] {
                [b'!' | b'^', ref rest @ ..] => (true, rest),
                ref all => (false, all),
            };
            let mut hit = false;
            while let Some(&lo) = set.first() {
                if set.len() >= 3 && set[1] == b'-' {
                    hit |= (lo..=set[2]).contains(&c);
                    set = &set[3..];
                } else {
                    hit |= lo == c;
                    set = &set[1..];
                }
            }
            (hit != negated).then_some(end + 1)
        }
        b if b == c => Some(i + 1),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("pci:v00008086d*sv*", "pci:v00008086d00001234sv00000000"));
        assert!(!glob("pci:v00008086d*", "pci:v000010DEd00001234"));
        assert!(glob("a*b*c", "axxbyybzzc"));
        assert!(!glob("a*b", "axxbc"));
        assert!(glob("usb:v1d[0-3]?", "usb:v1d2x"));
        assert!(!glob("usb:v1d[0-3]", "usb:v1d7"));
        assert!(glob("x[!0-3]", "x7"));
        assert!(glob("*", ""));
        assert!(!glob("?", ""));
    }

    #[test]
    fn names() {
        assert_eq!(name_of("kernel/drivers/hid/hid-generic.ko.zst"), "hid_generic");
        assert_eq!(name_of("kernel/fs/ext4/ext4.ko"), "ext4");
        assert_eq!(normalize("a-b[0-9]-c"), "a_b[0-9]_c");
        assert!(is_hardware("acpi*:PNP0C50:*"));
        assert!(!is_hardware("net_pf_10"));
        assert_eq!(bus_of("acpi*:PNP0C50:*"), "");
    }
}
