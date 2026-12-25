//! Runs the real binary against a small made-up machine.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Machine(PathBuf);

impl Machine {
    fn new(name: &str) -> Machine {
        let dir = std::env::temp_dir().join(format!("whittle-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let m = Machine(dir);
        let lib = "usr/lib/modules/6.1-test";
        m.write("proc/sys/kernel/osrelease", "6.1-test\n");
        m.write("proc/sys/kernel/random/boot_id", "boot-1\n");
        m.write("proc/uptime", "1000.50 900.00\n");
        m.write("proc/meminfo", "MemTotal: 4000000 kB\nMemAvailable: 1000000 kB\nSwapTotal: 100 kB\nSwapFree: 40 kB\n");
        m.write("proc/pressure/memory", "some avg10=0 avg60=0 avg300=0 total=50000000\n");
        m.write("proc/modules", "snd_card 4096 1 - Live 0x0\n");
        m.write("sys/devices/pci0/modalias", "pci:v00008086d00001234sv0\n");
        m.write(
            &format!("{lib}/modules.dep"),
            "kernel/sound/snd-card.ko.zst: kernel/sound/snd-core.ko.zst\n\
             kernel/sound/snd-core.ko.zst:\n\
             kernel/drivers/net/wifi.ko.zst: kernel/net/wifi-lib.ko.zst\n\
             kernel/net/wifi-lib.ko.zst:\n\
             kernel/crypto/aes.ko.zst:\n\
             kernel/fs/ext4/ext4.ko.zst:\n\
             kernel/drivers/usb/misc/gadget.ko.zst:\n\
             kernel/net/sctp/sctp.ko.zst:\n\
             kernel/net/helper.ko.zst:\n",
        );
        m.write(
            &format!("{lib}/modules.alias"),
            "# comment\nalias pci:v00008086d00001234sv* wifi\nalias usb:v1D6Bp* gadget\n\
             alias net-pf-2-proto-132 sctp\nalias helper-alias helper\n",
        );
        m.write(&format!("{lib}/modules.softdep"), "softdep wifi pre: helper-alias\n");
        m.write(&format!("{lib}/modules.builtin"), "kernel/drivers/tty/serial-core.ko\n");
        m
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn try_run(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_whittle"))
            .args(args)
            .arg("--root")
            .arg(&self.0)
            .arg("--state")
            .arg(self.state())
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .output()
            .unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    fn run(&self, args: &[&str]) -> String {
        let (ok, text) = self.try_run(args);
        assert!(ok, "{args:?} failed: {text}");
        text
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn blocked(m: &Machine) -> Vec<String> {
    let plan: serde_json::Value = serde_json::from_str(&m.run(&["plan", "--json"])).unwrap();
    plan["block"].as_object().unwrap().keys().cloned().collect()
}

#[test]
fn keeps_what_is_used_owned_protected_or_needed() {
    let m = Machine::new("keep");
    m.run(&["record"]);
    assert_eq!(blocked(&m), ["gadget", "sctp"]);
    assert!(m.run(&["why", "snd-core"]).contains("needed by snd_card"));
    assert!(m.run(&["why", "wifi"]).contains("drives a device here"));
    assert!(m.run(&["why", "helper"]).contains("needed by wifi"));
    assert!(m.run(&["why", "ext4"]).contains("protected (common filesystem)"));
    assert!(m.run(&["why", "gadget"]).contains("would load again if its hardware appeared"));
    assert!(m.run(&["why", "net-pf-2-proto-132"]).contains("you would decide"));
    assert!(m.run(&["why", "serial_core"]).contains("built into"));
    assert!(m.run(&["status"]).contains("5.0%"), "50s of stalls in 1000s");
}

#[test]
fn config_decides_but_never_breaks_a_kept_module() {
    let m = Machine::new("config");
    m.run(&["record"]);
    m.write("config/whittle/config.toml", "keep = [\"sct*\"]\nblock = [\"ext4\", \"snd-core\"]\n");
    assert_eq!(blocked(&m), ["ext4", "gadget"]);
    m.write("config/whittle/config.toml", "kepe = []\n");
    assert!(!m.try_run(&["plan"]).0, "a misspelled setting must not be ignored");
}

#[test]
fn suggests_from_what_the_machine_says() {
    let m = Machine::new("tune");
    // 4 GB, a hard disk, and zram with zswap in front of it.
    m.write("proc/meminfo", "MemTotal:        3900000 kB\nMemAvailable: 1000000 kB\n");
    m.write("proc/swaps", "Filename Type Size Used Priority\n/dev/zram0 partition 2000000 500000 100\n");
    m.write("sys/block/zram0/comp_algorithm", "lzo-rle lz4 [zstd] 842\n");
    m.write("sys/block/zram0/mm_stat", "300000000 100000000 110000000 0 0 0 0 0 0\n");
    m.write("sys/module/zswap/parameters/enabled", "Y\n");
    m.write("sys/kernel/mm/lru_gen/min_ttl_ms", "0\n");
    m.write("proc/sys/vm/swappiness", "60\n");
    m.write("proc/sys/vm/dirty_bytes", "0\n");
    m.write("proc/sys/vm/dirty_ratio", "20\n");
    m.write("proc/mounts", "proc /proc proc rw 0 0\n/dev/sda2 / ext4 rw 0 0\n");
    m.write("sys/devices/sda/queue/rotational", "1\n");
    m.write("sys/devices/sda/sda2/partition", "2\n");
    fs::create_dir_all(m.0.join("sys/class/block")).unwrap();
    std::os::unix::fs::symlink("../../devices/sda/sda2", m.0.join("sys/class/block/sda2")).unwrap();

    let found: serde_json::Value = serde_json::from_str(&m.run(&["tune", "--json"])).unwrap();
    let ids: Vec<&str> =
        found["suggestions"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["zswap", "zram-size", "swappiness", "zram-lz4", "dirty-bytes", "thrash-guard"]
    );
    assert_eq!(found["machine"]["swaps"][0]["zram"]["ratio"], 3.0);
    let text = m.run(&["tune"]);
    assert!(text.contains("compressed with zstd, 3.0 times smaller"), "{text}");
    assert!(text.contains("sudo sysctl vm.swappiness=150"), "{text}");
}

#[test]
fn explains_missing_data() {
    let m = Machine::new("missing");
    assert!(m.try_run(&["plan"]).1.contains("nothing recorded yet"));
    m.run(&["record"]);
    let (ok, text) = m.try_run(&["plan", "--kernel", "9.9-gone"]);
    assert!(!ok && text.contains("no modules found for kernel 9.9-gone"));
    assert!(m.try_run(&["backtest"]).1.contains("there is 1 so far"));
}

#[test]
fn backtest_finds_what_blocking_would_have_hit() {
    let m = Machine::new("backtest");
    m.run(&["record"]);
    // Days 10 and 11: a USB gadget and SCTP first show up on the second.
    let day = 86_400;
    let seen = |first: u64| format!("{{\"first\":{},\"last\":{}}}", first * day, 11 * day);
    let one = "{\"samples\":1,\"covered\":1,\"stalls\":{\"cpu\":0,\"memory\":0,\"io\":0},\"min_available_kb\":1,\"max_swap_kb\":0}";
    let text = format!(
        "{{\"version\":1,\"modules\":{{\"snd_card\":{},\"gadget\":{},\"sctp\":{},\"ext4\":{}}},\
         \"hardware\":{{}},\"days\":{{\"10\":{one},\"11\":{one}}},\"last\":null}}",
        seen(10), seen(11), seen(11), seen(11)
    );
    fs::write(Path::new(&m.state()).join("history.json"), text).unwrap();
    let out = m.run(&["backtest", "--after", "1"]);
    assert!(out.contains("2 blocked and then wanted, 1 of them needing your approval"), "{out}");
    assert!(!out.contains("ext4"), "protected modules are never blocked: {out}");
}
