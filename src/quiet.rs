//! A quiet machine to measure on, without closing anything.
//!
//! Switches to an empty text console, freezes every other program with the kernel's
//! cgroup freezer, and holds the CPU at a steady speed. Leaving puts it all back.
//!
//! The work happens in a systemd service, because the terminal that asked for it gets
//! frozen too. The way back is written to /run before anything changes, and systemd
//! runs it whenever the service ends: finished, failed, killed or out of time.
//! Nothing is stored on disk, so after a crash or power cut the machine starts normally.

use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const RUN: &str = "/run/whittle-quiet";
const UNIT: &str = "whittle-quiet";
const CGROUPS: &str = "/sys/fs/cgroup";
/// Tells `whittle bench` where it is running.
pub const MARK: &str = "WHITTLE_QUIET";
/// The slice everything of ours runs in, which is never frozen.
pub const SLICE: &str = "whittle.slice";

/// Services that keep running, by the start of their name. systemd and D-Bus are needed
/// to come back. Freezing the others could overheat the machine, make a hardware
/// watchdog reset it, or block disk access for everyone.
const KEEP: &[&str] = &[
    "systemd-", "dbus", "whittle",
    "thermald", "thinkfan", "fancontrol", "nbfc", "asusd", "tuxedo", "tccd", "coolercontrol",
    "i8k", "mbpfan", "nvidia-", "watchdog", "auditd", "multipathd", "iscsid", "lvm2", "dm-",
    "mdmon", "zfs", "nfs", "rpc", "mount", "ntfs-3g",
];

#[derive(Args)]
pub struct Quiet {
    /// Leave after this many minutes, whatever is happening
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=600))]
    limit: u32,
    /// Open a shell in the quiet state, and leave when it exits
    #[arg(long, conflicts_with = "command")]
    shell: bool,
    /// Run the command as you, in this folder, instead of as root in /. For something that
    /// needs a quiet machine but no special rights, such as a virtual machine
    #[arg(long)]
    as_me: bool,
    /// Show what would be frozen and changed, and do nothing
    #[arg(long)]
    dry_run: bool,
    /// What to run, as root unless --as-me [default: whittle bench check]
    #[arg(last = true)]
    command: Vec<String>,
}

/// Everything entering will change.
struct Plan {
    freeze: Vec<PathBuf>,
    /// Files to write, with the value for the quiet state.
    settings: Vec<(PathBuf, String)>,
}

impl Plan {
    fn make() -> Result<Plan> {
        let guarded = watched()?;
        let mut freeze = Vec::new();
        for dir in cgroups_in(Path::new(CGROUPS)) {
            // Sessions, containers and virtual machines each have a tree at the top.
            // Everything in system.slice is judged one at a time.
            match name(&dir).as_str() {
                "init.scope" | SLICE => {}
                "system.slice" => freeze.extend(cgroups_in(&dir).into_iter().filter(|d| {
                    let name = name(d);
                    (name.ends_with(".service") || name.ends_with(".scope"))
                        && !KEEP.iter().any(|k| name.starts_with(k))
                        && !guarded.contains(&name)
                })),
                _ => freeze.push(dir),
            }
        }

        let cpu = Path::new("/sys/devices/system/cpu");
        let mut settings = vec![
            (cpu.join("intel_pstate/no_turbo"), "1".to_string()),
            (cpu.join("cpufreq/boost"), "0".into()),
        ];
        for policy in subdirs(&cpu.join("cpufreq")) {
            settings.push((policy.join("scaling_governor"), "performance".into()));
        }
        settings.retain(|(path, _)| path.exists());
        Ok(Plan { freeze, settings })
    }

    /// A shell script that undoes the plan. Plain enough to read, or to run by hand.
    fn undo(&self, console: u16) -> Result<String> {
        let mut script = String::from("# Puts back what `whittle quiet` changed.\n");
        let mut put_back = |path: &Path, value: &str| {
            script += &format!(
                "{{ echo {} >{}; }} 2>/dev/null\n",
                quote(value),
                quote(&path.to_string_lossy())
            );
        };
        for (path, _) in &self.settings {
            put_back(path, fs::read_to_string(path)?.trim());
            // Changing the governor resets this one beside it.
            let preference = path.with_file_name("energy_performance_preference");
            if let Ok(value) = fs::read_to_string(&preference) {
                put_back(&preference, value.trim());
            }
        }
        for dir in &self.freeze {
            put_back(&dir.join("cgroup.freeze"), "0");
        }
        let me = std::env::current_exe()?;
        script += &format!("{} quiet-console {console}\n", quote(&me.to_string_lossy()));
        Ok(script)
    }
}

pub fn run(options: Quiet) -> Result<()> {
    if options.dry_run {
        let plan = Plan::make()?;
        say!("Would freeze:");
        for dir in &plan.freeze {
            say!("  {}", name(dir));
        }
        say!("Would set, and put back afterwards:");
        for (path, value) in &plan.settings {
            say!("  {} to {value}", path.display());
        }
        return Ok(());
    }

    let me = std::env::current_exe()?;
    // SAFETY: this cannot fail and touches no memory of ours.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("This needs root, so it continues with sudo.");
        let error = Command::new("sudo").arg(me).args(std::env::args_os().skip(1)).exec();
        return Err(error).context("starting sudo");
    }
    ensure!(
        !Path::new(RUN).exists(),
        "already in the quiet state, or it did not end cleanly. \
         To leave it: systemctl stop {UNIT}; sh {RUN}/undo; rm -r {RUN}"
    );
    let caller = options.as_me.then(Caller::find).transpose()?;
    let console = free_console()?;

    say!("Switching to a text screen and freezing everything else.");
    say!("It ends by itself, after {} minutes at most. Ctrl-C there ends it sooner.", options.limit);
    let mut start = Command::new("systemd-run");
    start
        .args(["--quiet", "--wait", "--collect", "--expand-environment=no"])
        .arg(format!("--unit={UNIT}"))
        .arg(format!("--slice={SLICE}"))
        .arg("--setenv=TERM=linux")
        .arg(format!("--setenv={MARK}=1"));
    match &caller {
        Some(who) => start
            .arg(format!("--setenv=HOME={}", who.home))
            .arg("--working-directory")
            .arg(std::env::current_dir()?),
        None => start.args(["--setenv=HOME=/root", "--setenv=XDG_STATE_HOME=/var/lib"]),
    };
    for property in [
        "Type=exec".to_string(),
        "StandardInput=tty-force".into(),
        "StandardOutput=tty".into(),
        "StandardError=tty".into(),
        format!("TTYPath=/dev/tty{console}"),
        "TTYReset=yes".into(),
        format!("RuntimeMaxSec={}min", options.limit),
        "TimeoutStopSec=10".into(),
        format!("ExecStopPost=/bin/sh {RUN}/undo"),
    ] {
        start.arg("--property").arg(property);
    }
    // Closing the lid or being idle must not suspend a machine in this state.
    start
        .args(["--", "systemd-inhibit", "--what=idle:sleep:handle-lid-switch", "--who=whittle"])
        .arg("--why=Measuring on a quiet machine")
        .arg(&me)
        .args(["quiet-inside", &console.to_string()]);
    if options.shell {
        start.arg("--shell");
    }
    start.arg("--");
    if let Some(who) = &caller {
        // Only the command changes user. Freezing and coming back still need root.
        start.arg("setpriv").arg(format!("--reuid={}", who.uid)).arg(format!("--regid={}", who.gid));
        start.args(["--init-groups", "--"]);
    }
    match options.command.split_first() {
        // Found through our own path: root's PATH may not have it.
        Some((first, rest)) if first == "whittle" => start.arg(&me).args(rest),
        Some(_) => start.args(&options.command),
        None if options.shell => {
            start.arg(std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()))
        }
        None => start.arg(&me).args(["bench", "check"]),
    };

    // This process is frozen from here until it is over.
    let begun = Instant::now();
    let status = start.status().context("starting systemd-run")?;
    let output = fs::read(Path::new(RUN).join("log")).unwrap_or_default();
    let entered = Path::new(RUN).join("undo").exists();
    let _ = fs::remove_dir_all(RUN);
    std::io::stdout().write_all(&output)?;
    say!("Back to normal.");
    if begun.elapsed() >= Duration::from_secs(options.limit as u64 * 60) {
        bail!("the time limit of {} minutes ran out", options.limit);
    }
    ensure!(entered, "could not start. See: journalctl -u {UNIT}");
    ensure!(status.success(), "the command did not finish successfully");
    Ok(())
}

/// Who asked, seen through sudo.
struct Caller {
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: String,
}

impl Caller {
    fn find() -> Result<Caller> {
        let id = |name| std::env::var(name).ok().and_then(|v| v.parse().ok());
        let (Some(uid), Some(gid)) = (id("SUDO_UID"), id("SUDO_GID")) else {
            bail!("--as-me needs to know who you are. Start it as yourself, without root");
        };
        // SAFETY: nothing else here uses the static entry that this returns.
        let entry = unsafe { libc::getpwuid(uid) };
        ensure!(!entry.is_null(), "there is no user {uid}");
        // SAFETY: a found entry has a home, ending in a null byte.
        let home = unsafe { std::ffi::CStr::from_ptr((*entry).pw_dir) };
        Ok(Caller { uid, gid, home: home.to_string_lossy().into() })
    }
}

/// The part that runs in the service, on the text console.
pub fn inside(console: u16, shell: bool, command: &[String]) -> Result<i32> {
    let (first, rest) = command.split_first().context("nothing to run")?;
    // Ctrl-C is for the command. Caught here rather than ignored, because a child
    // would inherit being told to ignore it.
    extern "C" fn nothing(_: libc::c_int) {}
    // SAFETY: the handler does nothing.
    unsafe { libc::signal(libc::SIGINT, nothing as *const () as libc::sighandler_t) };

    let plan = Plan::make()?;
    fs::DirBuilder::new().mode(0o700).create(RUN).with_context(|| format!("creating {RUN}"))?;
    let undo = Path::new(RUN).join("undo");
    fs::write(&undo, plan.undo(consoles()?.active)?)?;

    // First, while the desktop is awake: it has to agree to give up the screen.
    show_console(console)?;
    for (path, value) in &plan.settings {
        if let Err(e) = fs::write(path, value) {
            eprintln!("Note: could not set {}: {e}", path.display());
        }
    }
    for dir in &plan.freeze {
        // It may have ended since we looked.
        let _ = fs::write(dir.join("cgroup.freeze"), "1");
    }
    let begun = Instant::now();
    for dir in &plan.freeze {
        while !frozen(dir) {
            if begun.elapsed() > Duration::from_secs(5) {
                eprintln!("Note: {} is still running.", name(dir));
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    eprintln!("Quiet: {} groups of programs frozen.\n", plan.freeze.len());
    // Let the disk and the CPU settle.
    std::thread::sleep(Duration::from_secs(2));

    let mut child = Command::new(first);
    child.args(rest);
    if shell {
        eprintln!("Type exit to leave.");
        // Its exit status is only that of the last thing typed, so leaving is success.
        child.status().with_context(|| format!("starting {first}"))?;
        return Ok(0);
    }
    // Shown here, and kept to show again in the terminal that asked.
    let (mut output, input) = std::io::pipe()?;
    child.stdin(Stdio::null()).stdout(input.try_clone()?).stderr(input);
    let mut running = child.spawn().with_context(|| format!("starting {first}"))?;
    drop(child); // It holds the writing ends, and reading would never finish.
    let mut log = File::create(Path::new(RUN).join("log"))?;
    let mut buf = [0; 4096];
    loop {
        match output.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                log.write_all(&buf[..n])?;
                std::io::stderr().write_all(&buf[..n])?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(running.wait()?.code().unwrap_or(1))
}

/// Services that must report to systemd on time, or be killed as hung.
fn watched() -> Result<BTreeSet<String>> {
    let out = Command::new("systemctl")
        .args(["show", "*.service", "--property=Id,WatchdogUSec"])
        .output()
        .context("starting systemctl")?;
    ensure!(out.status.success(), "systemctl failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .split("\n\n")
        .filter(|unit| {
            let limit = unit.lines().find_map(|l| l.strip_prefix("WatchdogUSec="));
            !matches!(limit, None | Some("0" | "infinity"))
        })
        .filter_map(|unit| unit.lines().find_map(|l| l.strip_prefix("Id=")).map(String::from))
        .collect())
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    list.sort();
    list
}

/// Groups directly below `dir` with something running in them.
fn cgroups_in(dir: &Path) -> Vec<PathBuf> {
    let mut list = subdirs(dir);
    list.retain(|d| event(d, "populated"));
    list
}

fn frozen(cgroup: &Path) -> bool {
    !cgroup.exists() || event(cgroup, "frozen")
}

fn event(cgroup: &Path, key: &str) -> bool {
    fs::read_to_string(cgroup.join("cgroup.events"))
        .is_ok_and(|t| t.lines().any(|l| l.strip_prefix(key) == Some(" 1")))
}

fn name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into()
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The kernel's `struct vt_stat`.
#[repr(C)]
#[derive(Default)]
struct Consoles {
    active: u16,
    signal: u16,
    /// One bit for each console in use.
    used: u16,
}

const VT_GETSTATE: libc::c_ulong = 0x5603;
const VT_ACTIVATE: libc::c_ulong = 0x5606;

fn consoles() -> Result<Consoles> {
    let tty = File::open("/dev/tty0").context("this machine has no text consoles")?;
    let mut state = Consoles::default();
    // SAFETY: the kernel fills in a struct of exactly this layout.
    let failed = unsafe { libc::ioctl(tty.as_raw_fd(), VT_GETSTATE as _, &mut state) };
    ensure!(failed == 0, "asking for the consoles: {}", std::io::Error::last_os_error());
    Ok(state)
}

/// One past those where systemd starts login prompts.
fn free_console() -> Result<u16> {
    let used = consoles()?.used;
    (8..16)
        .find(|n| used & (1 << n) == 0 && Path::new(&format!("/dev/tty{n}")).exists())
        .context("every text console is in use")
}

pub fn show_console(number: u16) -> Result<()> {
    let tty = File::open("/dev/tty0")?;
    // SAFETY: this request takes a plain number.
    let failed = unsafe { libc::ioctl(tty.as_raw_fd(), VT_ACTIVATE as _, number as libc::c_int) };
    ensure!(failed == 0, "switching screens: {}", std::io::Error::last_os_error());
    let begun = Instant::now();
    while consoles()?.active != number {
        ensure!(begun.elapsed() < Duration::from_secs(10), "the desktop did not give up the screen");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_survives_odd_names() {
        assert_eq!(quote(r"a'b\x2d"), r"'a'\''b\x2d'");

        let script = format!("printf %s {}", quote(r"a'b\x2d"));
        let out = Command::new("sh").arg("-c").arg(script).output().unwrap();
        assert_eq!(out.stdout, br"a'b\x2d");
    }

    #[test]
    fn undo_restores_settings_before_waking_anything() {
        let dir = std::env::temp_dir().join(format!("whittle-quiet-{}", std::process::id()));
        fs::create_dir_all(dir.join("group")).unwrap();
        for (file, value) in [("governor", "powersave\n"), ("group/cgroup.freeze", "1\n")] {
            fs::write(dir.join(file), value).unwrap();
        }
        let plan = Plan {
            freeze: vec![dir.join("gone"), dir.join("group")],
            settings: vec![(dir.join("governor"), "performance".into())],
        };
        let undo = plan.undo(1).unwrap();
        fs::write(dir.join("governor"), "performance").unwrap();
        // All but the last line, which would switch the screen.
        let script = undo.rsplit_once("\n'").unwrap().0;
        assert!(undo.ends_with("quiet-console 1\n"));
        assert!(Command::new("sh").arg("-c").arg(script).status().unwrap().success());
        let read = |f: &str| fs::read_to_string(dir.join(f)).unwrap();
        assert_eq!((read("governor").as_str(), read("group/cgroup.freeze").as_str()), ("powersave\n", "0\n"));
        assert!(script.find("governor").unwrap() < script.find("cgroup.freeze").unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
