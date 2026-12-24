//! Small jobs that stand in for what people feel. Each prints one number: seconds,
//! lower is better. Each runs in its own process, so nothing carries over.

use anyhow::{ensure, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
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
    /// Responding to input while every core is busy
    Respond,
    /// Starting small programs
    Start,
}

const MIB: usize = 1 << 20;
const PAGE: usize = 4096;
/// Each job times this many short slices and gives the middle one, so a burst of
/// activity elsewhere spoils a slice and not the result.
const SLICES: usize = 8;
const SLICE: Duration = Duration::from_millis(250);

fn middle_slice(mut slice: impl FnMut() -> Result<f64>) -> Result<f64> {
    let all = (0..SLICES).map(|_| slice()).collect::<Result<Vec<_>>>()?;
    Ok(super::stats::median(&all))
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
            Workload::Respond => wake_when_busy(),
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
fn full_memory(limit: usize) -> Result<f64> {
    let mut random = Random(0x9e37_79b9);
    let mut memory = vec![0u8; limit / 4 * 5];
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
    visit(4 * SLICE);
    let each = middle_slice(|| Ok(visit(SLICE)))?;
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
    middle_slice(|| {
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
/// kept small to spare the disk.
fn save_during_copy(dir: &Path) -> Result<f64> {
    let (big, small) = (dir.join("bench-copy"), dir.join("bench-save"));
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        let copy = s.spawn(|| -> Result<()> {
            let written = (|| {
                let mut file = File::create(&big)?;
                let mut buf = vec![0u8; MIB];
                Random(3).fill(&mut buf);
                for _ in 0..64 {
                    file.write_all(&buf)?;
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

/// Keep every core busy, sleep a millisecond at a time, and see how late we wake.
/// Gives the average of the worst 5%, because hitches are what people notice.
fn wake_when_busy() -> Result<f64> {
    const NAP: Duration = Duration::from_millis(1);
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
        let result = middle_slice(|| {
            let (start, mut late) = (Instant::now(), Vec::new());
            while start.elapsed() < SLICE {
                let nap = Instant::now();
                std::thread::sleep(NAP);
                late.push(nap.elapsed().saturating_sub(NAP).as_secs_f64());
            }
            late.sort_by(f64::total_cmp);
            let worst = &late[late.len() - (late.len() / 20).max(1)..];
            Ok(worst.iter().sum::<f64>() / worst.len() as f64)
        });
        done.store(true, Ordering::Relaxed);
        result
    })
}

fn start_programs() -> Result<f64> {
    middle_slice(|| {
        let (start, mut runs) = (Instant::now(), 0u32);
        while start.elapsed() < SLICE {
            let status = Command::new("true").status().context("starting `true`")?;
            ensure!(status.success(), "`true` failed");
            runs += 1;
        }
        Ok(start.elapsed().as_secs_f64() / runs as f64)
    })
}
