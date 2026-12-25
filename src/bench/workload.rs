//! Small jobs that stand in for what people feel. Each prints one number: seconds,
//! lower is better. Each runs in its own process, so nothing carries over.

use anyhow::{ensure, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workload {
    /// Switching between programs when memory is full
    Memory,
    /// Opening files that are not in memory yet
    Open,
    /// Saving a small file during a large copy
    Save,
    /// Drawing smoothly while every core is busy
    Respond,
    /// Starting small programs
    Start,
}

const MIB: usize = 1 << 20;
const PAGE: usize = 4096;
/// Most jobs time this many short slices and give the middle one, so a burst of
/// activity elsewhere spoils a slice and not the result.
const SLICES: usize = 8;
const SLICE: Duration = Duration::from_millis(250);

fn middle_slice(slices: usize, mut slice: impl FnMut() -> Result<f64>) -> Result<f64> {
    let all = (0..slices).map(|_| slice()).collect::<Result<Vec<_>>>()?;
    Ok(super::stats::median(&all))
}

/// Stay on one of the fastest cores. Many processors mix fast and slow ones, and which
/// kind a job happened to land on would drown out what is being compared.
fn stay_on_fast_core() {
    let speed = |cpu: usize| {
        fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    // SAFETY: a zeroed set is an empty one, and the calls only fill or read the sets
    // they are given. If pinning is refused, the job still runs, only less steadily.
    unsafe {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let mut allowed: libc::cpu_set_t = std::mem::zeroed();
        libc::sched_getaffinity(0, size, &mut allowed);
        let fastest = (0..libc::CPU_SETSIZE as usize)
            .filter(|cpu| libc::CPU_ISSET(*cpu, &allowed))
            // The last of equals: the first core tends to handle interrupts.
            .max_by_key(|cpu| speed(*cpu));
        if let Some(cpu) = fastest {
            let mut one: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut one);
            libc::sched_setaffinity(0, size, &one);
        }
    }
}

impl Workload {
    pub const ALL: &[Workload] =
        &[Workload::Memory, Workload::Open, Workload::Save, Workload::Respond, Workload::Start];

    pub fn name(self) -> &'static str {
        match self {
            Workload::Memory => "memory",
            Workload::Open => "open",
            Workload::Save => "save",
            Workload::Respond => "respond",
            Workload::Start => "start",
        }
    }

    /// Run it here and now. `memory` is how much the memory test may hold in RAM.
    pub fn run(self, dir: &Path, memory: usize) -> Result<f64> {
        match self {
            Workload::Memory => full_memory(memory),
            Workload::Open => cold_reads(dir),
            Workload::Save => save_during_copy(dir),
            Workload::Respond => work_when_busy(),
            Workload::Start => start_programs(),
        }
    }
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes()[..chunk.len()]);
        }
    }
}

/// Use a quarter more memory than fits, going back mostly to a few favourite pages, and
/// time each visit to a page. Half of every page is noise and half zeros, which
/// compresses about as well as ordinary programs' memory. Asking for much more would
/// fail with zram, which keeps what it compresses in the same memory.
///
/// Uses small pages only. Large ones get split up as memory fills, by a different
/// amount each time. So this says nothing about huge page settings.
fn full_memory(limit: usize) -> Result<f64> {
    let mut random = Random(0x9e37_79b9);
    stay_on_fast_core();
    let mut memory = vec![0u8; limit / 4 * 5];
    let edge = memory.as_ptr().align_offset(PAGE);
    // SAFETY: from the first page boundary to the end is all ours, and this only
    // changes which page size the kernel picks.
    unsafe {
        let start = memory.as_mut_ptr().add(edge).cast();
        libc::madvise(start, memory.len() - edge, libc::MADV_NOHUGEPAGE);
    }
    for page in memory.chunks_mut(PAGE) {
        let half = page.len() / 2;
        random.fill(&mut page[..half]);
    }
    let pages = memory.len() / PAGE;
    let mut visit = |length: Duration| {
        let (start, mut visits) = (Instant::now(), 0u32);
        while start.elapsed() < length {
            let page = match random.below(10) {
                0..8 => random.below(pages / 4),
                _ => random.below(pages),
            };
            // Written as well as read, so it has to be swapped out again.
            let byte = &mut memory[page * PAGE];
            *byte = std::hint::black_box(byte.wrapping_add(1));
            visits += 1;
        }
        start.elapsed().as_secs_f64() / visits as f64
    };
    // Let the kernel learn which pages are popular before timing.
    visit(6 * SLICE);
    let each = middle_slice(2 * SLICES, || Ok(visit(SLICE)))?;
    let swapped = fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|l| l.strip_prefix("VmSwap:")?.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    ensure!(swapped > 0, "memory never filled up, so this measured nothing");
    Ok(each)
}

/// Read scattered pieces of a file after dropping it from memory.
fn cold_reads(dir: &Path) -> Result<f64> {
    const SIZE: usize = 256 * MIB;
    const PIECE: usize = 64 * 1024;
    let path = dir.join("bench-data");
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) != SIZE as u64 {
        let mut file = File::create(&path)?;
        let (mut random, mut buf) = (Random(1), vec![0u8; MIB]);
        for _ in 0..SIZE / MIB {
            random.fill(&mut buf);
            file.write_all(&buf)?;
        }
        file.sync_all()?;
    }
    let mut file = File::open(&path)?;
    // SAFETY: the descriptor is open, and the call only takes numbers.
    let failed = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    ensure!(failed == 0, "could not drop {} from memory", path.display());

    let mut order: Vec<usize> = (0..SIZE / PIECE).collect();
    let mut random = Random(2);
    for i in (1..order.len()).rev() {
        order.swap(i, random.below(i + 1));
    }
    let mut buf = vec![0u8; PIECE];
    // Every slice reads pieces no other has, or they would come from memory.
    let mut slices = order.chunks(order.len() / SLICES);
    middle_slice(SLICES, || {
        let (start, mut reads) = (Instant::now(), 0u32);
        for piece in slices.next().expect("one chunk for each slice") {
            file.seek(SeekFrom::Start((piece * PIECE) as u64))?;
            file.read_exact(&mut buf)?;
            reads += 1;
            if start.elapsed() > SLICE {
                break;
            }
        }
        Ok(start.elapsed().as_secs_f64() / reads as f64)
    })
}

/// Save a small file over and over while 64 MiB is written beside it. The amount is
/// kept small to spare the disk, and spread over two seconds: a fast disk would take it
/// all at once, leaving time for only a handful of saves.
fn save_during_copy(dir: &Path) -> Result<f64> {
    let (big, small) = (dir.join("bench-copy"), dir.join("bench-save"));
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        let copy = s.spawn(|| -> Result<()> {
            let written = (|| {
                let mut file = File::create(&big)?;
                let mut buf = vec![0u8; MIB];
                Random(3).fill(&mut buf);
                let start = Instant::now();
                for n in 1..=64 {
                    file.write_all(&buf)?;
                    let due = n * Duration::from_secs(2) / 64;
                    std::thread::sleep(due.saturating_sub(start.elapsed()));
                }
                file.sync_all()
            })();
            done.store(true, Ordering::Release);
            Ok(written?)
        });
        let saves = (|| -> Result<f64> {
            let (start, mut saves) = (Instant::now(), 0u32);
            while saves == 0 || !done.load(Ordering::Acquire) {
                let mut file = File::create(&small)?;
                file.write_all(&[saves as u8; PAGE])?;
                file.sync_all()?;
                saves += 1;
            }
            Ok(start.elapsed().as_secs_f64() / saves as f64)
        })();
        copy.join().expect("the copy does not panic")?;
        saves
    });
    let _ = fs::remove_file(big);
    let _ = fs::remove_file(small);
    result
}

/// Keep every core busy, and act like a program drawing on the screen: wait a moment,
/// then do a few milliseconds of work. Times how long that takes from waking up. Waking
/// alone would say little, since the kernel does that promptly on the busiest machine.
///
/// Gives the time that 95% stay under: worse than typical, without hanging on the few
/// freak delays that differ every time.
fn work_when_busy() -> Result<f64> {
    const WAIT: Duration = Duration::from_millis(5);
    const WORK: u32 = 2_000_000;
    let done = AtomicBool::new(false);
    let cores = std::thread::available_parallelism()?.get();
    std::thread::scope(|s| {
        for _ in 0..cores {
            s.spawn(|| {
                let mut random = Random(4);
                while !done.load(Ordering::Relaxed) {
                    std::hint::black_box(random.next());
                }
            });
        }
        let result = middle_slice(SLICES, || {
            let (start, mut took) = (Instant::now(), Vec::new());
            // Slow machines need longer to give enough to choose from.
            while start.elapsed() < Duration::from_millis(400) || took.len() < 10 {
                let begun = Instant::now();
                std::thread::sleep(WAIT);
                let mut random = Random(5);
                for _ in 0..WORK {
                    std::hint::black_box(random.next());
                }
                took.push(begun.elapsed().saturating_sub(WAIT).as_secs_f64());
            }
            took.sort_by(f64::total_cmp);
            Ok(took[(took.len() - 1) * 95 / 100])
        });
        done.store(true, Ordering::Relaxed);
        result
    })
}

pub const FRAME: Duration = Duration::from_micros(16_667);

/// Times each frame from when it was due to when it was done. Gives when it was due, in
/// seconds since the first, and how long it took.
pub fn frames(running: impl Fn() -> bool) -> Vec<(f64, f64)> {
    let (begun, mut took) = (Instant::now(), Vec::new());
    let mut due = begun;
    while running() {
        due = (due + FRAME).max(Instant::now());
        std::thread::sleep(due - Instant::now());
        std::hint::black_box(draw());
        took.push(((due - begun).as_secs_f64(), due.elapsed().as_secs_f64()));
    }
    took
}

/// Act like a program with many tabs: three times a second, turn to any of them, going
/// through its 8 MiB of memory and a few parts of a file. Gives how long each took.
pub fn be_used(seconds: u64, memory: usize, file: &Path) -> Result<Vec<f64>> {
    let mut random = Random(7);
    let mut held = noisy_memory(memory, &mut random);
    let tabs = (memory / (8 * MIB)).max(1);
    let file = File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let parts = (file.metadata()?.len() / PAGE as u64).max(1) as usize;
    let (begun, mut took, mut buf) = (Instant::now(), Vec::new(), vec![0u8; PAGE]);
    while begun.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        let tab = held.chunks_mut(8 * MIB).nth(random.below(tabs)).expect("one of them");
        tab.iter_mut().step_by(PAGE).for_each(|byte| *byte ^= 1);
        for _ in 0..8 {
            file.read_at(&mut buf, (random.below(parts) * PAGE) as u64)?;
        }
        took.push(start.elapsed().as_secs_f64());
    }
    Ok(took)
}

/// Act like a program that is left alone and then turned to, which takes a quarter of its
/// memory at once. Gives how long that took.
pub fn be_idle(memory: usize, wake: &Path) -> Result<f64> {
    let mut held = noisy_memory(memory, &mut Random(9));
    while !wake.exists() {
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    for part in held.chunks_mut(4 * MIB).step_by(4) {
        part.iter_mut().step_by(PAGE).for_each(|byte| *byte ^= 1);
    }
    Ok(start.elapsed().as_secs_f64())
}

/// Saves a small file over and over, as an editor does, and gives how long each took.
pub fn saves(dir: &Path, end: &Path) -> Result<Vec<f64>> {
    let small = dir.join("bench-save");
    let mut took = vec![];
    while !end.exists() {
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        let mut file = File::create(&small)?;
        file.write_all(&[7; PAGE])?;
        file.sync_all()?;
        took.push(start.elapsed().as_secs_f64());
    }
    let _ = fs::remove_file(small);
    Ok(took)
}

/// Act like a program being opened: fill its memory, reading a part of a file now and then.
pub fn be_opened(memory: usize, file: &Path) -> Result<f64> {
    let start = Instant::now();
    let mut random = Random(10);
    let file = File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let parts = (file.metadata()?.len() / PAGE as u64).max(1) as usize;
    let (mut held, mut buf) = (Vec::with_capacity(memory), vec![0u8; PAGE]);
    while held.len() < memory {
        held.extend(noisy_memory(MIB, &mut random));
        file.read_at(&mut buf, (random.below(parts) * PAGE) as u64)?;
    }
    std::hint::black_box(&held);
    Ok(start.elapsed().as_secs_f64())
}

/// Go round and round in this much memory, and note in `progress` how many MiB were visited.
pub fn fill_memory(memory: usize, progress: &Path) -> Result<()> {
    let mut held = noisy_memory(memory, &mut Random(8));
    let mut visited = 0;
    loop {
        for part in held.chunks_mut(16 * MIB) {
            part.iter_mut().step_by(PAGE).for_each(|byte| *byte ^= 1);
            visited += part.len() / MIB;
            fs::write(progress, visited.to_string())?;
        }
    }
}

/// Half of every page is noise and half zeros, which compresses about as well as ordinary
/// programs' memory.
fn noisy_memory(size: usize, random: &mut Random) -> Vec<u8> {
    let mut memory = vec![0u8; size];
    for page in memory.chunks_mut(PAGE) {
        let half = page.len() / 2;
        random.fill(&mut page[..half]);
    }
    memory
}

/// Sorting, text and lookups, as laying out a page takes. A loop of plain arithmetic would
/// not do: slow cores can be as quick at that as fast ones, and at other things half as
/// quick. Takes under half of a frame on a fast core of a 2022 laptop.
pub fn draw() -> usize {
    draw_part(ITEMS)
}

const ITEMS: usize = 12_000;

/// About how long `draw` would take right now without waiting for a turn, in seconds, for next
/// to no work. It counts how fast the core runs, and what shares it.
pub fn frame_now() -> f64 {
    const PART: usize = 8;
    std::hint::black_box(draw_part(ITEMS / PART));
    let mut took = [0.0; 3].map(|_| {
        let start = crate::cores::own_time();
        std::hint::black_box(draw_part(ITEMS / PART));
        crate::cores::own_time() - start
    });
    took.sort_by(f64::total_cmp);
    took[1] * PART as f64
}

fn draw_part(items: usize) -> usize {
    let mut random = Random(6);
    let mut items: Vec<(u64, String)> = (0..items)
        .map(|n| {
            let key = random.next() >> 40;
            (key, format!("item {n} at {key}"))
        })
        .collect();
    items.sort_unstable();
    let places: HashMap<&str, u64> = items.iter().map(|(key, text)| (text.as_str(), *key)).collect();
    items.iter().filter(|(key, text)| places.get(text.as_str()) == Some(key) && text.contains("77")).count()
}

fn start_programs() -> Result<f64> {
    middle_slice(SLICES, || {
        let (start, mut runs) = (Instant::now(), 0u32);
        while start.elapsed() < SLICE {
            let status = Command::new("true").status().context("starting `true`")?;
            ensure!(status.success(), "`true` failed");
            runs += 1;
        }
        Ok(start.elapsed().as_secs_f64() / runs as f64)
    })
}
