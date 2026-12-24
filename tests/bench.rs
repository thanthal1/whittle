//! Whatever goes wrong while comparing, the machine must end up in setup A.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Start comparing. Each side writes its letter to a log, and B then runs `then`.
fn start(name: &str, then: &str) -> (Child, PathBuf) {
    let dir = std::env::temp_dir().join(format!("whittle-bench-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let log = dir.join("log");
    let child = Command::new(env!("CARGO_BIN_EXE_whittle"))
        .arg("--state")
        .arg(&dir)
        .args(["bench", "ab", "--rounds", "2", "start", "--a"])
        .arg(format!("echo a >>'{}'", log.display()))
        .arg("--b")
        .arg(format!("echo b >>'{}'; {then}", log.display()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (child, dir)
}

fn finish(mut child: Child, dir: PathBuf) -> (bool, String) {
    let ok = child.wait().unwrap().success();
    let log = fs::read_to_string(dir.join("log")).unwrap().replace('\n', "");
    fs::remove_dir_all(dir).unwrap();
    (ok, log)
}

#[test]
fn takes_turns_and_ends_on_a() {
    let (child, dir) = start("turns", "true");
    // Warm-up, then two rounds with the order swapped each time, then A put back.
    assert_eq!(finish(child, dir), (true, "abbaaba".into()));
}

#[test]
fn puts_a_back_when_b_fails() {
    let (child, dir) = start("fails", "false");
    assert_eq!(finish(child, dir), (false, "aba".into()));
}

#[test]
fn puts_a_back_when_interrupted() {
    let (child, dir) = start("interrupted", "true");
    let begun = Instant::now();
    while !fs::read_to_string(dir.join("log")).unwrap_or_default().contains('b') {
        assert!(begun.elapsed() < Duration::from_secs(30), "B never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    assert_eq!(finish(child, dir), (false, "aba".into()));
}
