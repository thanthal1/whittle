# Design

## Principles

- **Prove it.** A performance change stays only if it clearly beats run-to-run noise.
- **Undo everything.** whittle writes only its own files and saves what was there.
- **Cost nothing when idle.** No daemon. A timer records, and the kernel's own module
  requests trigger everything else.
- **Never trade security for speed.** CPU mitigations are left alone.
- **Stand alone.** It works on any distribution and knows nothing about Manifest OS.

## Stages

Each stage has a question that decides whether the next one is worth building.

| | Stage | Question | State |
|---|---|---|---|
| 1 | Record, catalog, plan | Does the set of modules in use settle within weeks? | Built, collecting data |
| 2 | Benchmarks | Can it detect a known change, such as zram on or off? | Yes for large changes. Small ones need a quiet machine |
| 3 | Memory and disk tuning, with undo | Does it clearly help a 4 GB machine over its distribution's defaults? | `tune` suggests. A first look says yes, against swap on a disk. Applying and undoing are next |
| 4 | Block and restore modules | Is a wrongly blocked module restored without the user noticing? | |
| 5 | Choose a `sched_ext` scheduler | Does any beat the default on this machine? | |
| 6 | Kernel built from the machine's own AutoFDO profile | Does a manual trial gain at least 3% on real work? | |

If stage 3 fails its question, whittle is a hardening tool and should say so.

## How stage 1 decides

A module is kept for the first of these that applies: the config names it, it has been
seen loaded, it matches hardware seen here, or it is protected. Everything those
depend on is kept too, soft dependencies included. The rest could be blocked.

Only loadable modules are considered. Leaving out built-in features makes programs fail
with vague errors that can't be traced back to the cause.

History keeps when each module and device was first and last seen, not every sample.
That bounds its size, and `backtest` can rebuild what was known on any earlier day.

## How stage 2 decides

- **In pairs.** A and B run close together, and which goes first swaps every round, so
  slow drift cancels out. A first round is thrown away.
- **As ratios.** Results are compared by the ratio within each pair, with a t interval.
  The 5% chance of a false alarm is shared among the jobs being run.
- **Boots count once.** Runs within one boot resemble each other, so `compare` uses one
  number per boot and refuses to judge from a single one.
- **Middle slice.** Each job times eight short slices and gives the median. That ignores
  brief bursts from other programs, and also hides stalls that hit fewer than half the
  slices.

`tests/vm/swap.sh` is the test of the question above, in two small virtual machines.
On 2026-12-24, with four rounds:

| Compared | Change | Verdict |
|---|---|---|
| `memory`: eMMC-speed swap against zram | -99.4% (-99.6% to -99.2%) | Better |
| `memory`: eMMC-speed swap against itself | -72% (-98.5% to +400%) | Unclear |
| `save`: other programs saving and using the CPU | +34% (+23% to +47%) | Worse |
| `respond`: the same | +74% (+57% to +94%) | Worse |

Swapping to a slow disk is itself erratic, so changes among disk settings will need more
rounds than changes to zram.

### What made the jobs noisy

Found by measuring on a laptop with fast and slow cores (i7-1260P), where the first
versions could only show very large changes:

- **Which core a job lands on.** `memory` now stays on one fast core.
- **Huge pages.** They are split as memory fills, by a different amount each time, so
  `memory` uses small pages. Huge page settings will need a job of their own.
- **Too few samples.** A fast SSD left time for eight saves. Spreading the same 64 MiB
  over two seconds gives about 280.
- **Freak delays.** `respond` averaged its worst 5%, so one delay decided the result. It
  also timed only waking up, which 32 extra busy programs did not slow at all. It now
  times waking up and then doing a few milliseconds of work.

### The quiet state

`whittle quiet` freezes other programs with the cgroup freezer instead of restarting into
a minimal system. Nothing has to be closed, and there is no boot setting that could be
left behind. The steps are:

1. Start a systemd service on an unused text console. It has to be a service, since the
   terminal that asked is frozen too.
2. Write a script that undoes everything to `/run`. systemd runs it whenever the service
   ends, for any reason, and stops the service at the time limit.
3. Switch the screen first, while the desktop is awake: it has to agree to let go.
4. Set the CPU, then freeze `user.slice`, `machine.slice` and most of `system.slice`.

These keep running: systemd and D-Bus, which are needed to come back; services with a
systemd watchdog, which would be killed as hung; fan control and hardware watchdogs, where
freezing could overheat or reset the machine; and storage daemons.

`tests/vm/quiet.sh` checks it in virtual machines: success, failure, Ctrl-C, a shell, the
time limit, whittle being killed, `--as-me`, and a desktop that won't give up the screen. Not covered:
a real graphical desktop, CPU settings on real hardware, and timers that start new
services midway, which are not frozen.

Kernels still have to be compared across restarts, with `bench run` inside `quiet`.

Known limits:

- The ranges when comparing that laptop with itself:

  | Job | First version, `quiet`, 10 rounds | Now, desktop in use, 5 rounds |
  |---|---|---|
  | `memory` | -28% to +35% | -24% to +31% |
  | `open` | ±1.2% | -17% to +15% |
  | `save` | -13% to +13% | -2.9% to +2.6% |
  | `respond` | -18% to +48% | -2.5% to +2.3% |
  | `start` | -1.6% to +3.2% | -11% to +13% |

  The current version has not been measured in `quiet` yet.
- Boot time is not measured yet.

### Learned on the way: the thrashing guard

The multi-generational LRU can kill a program when the memory used in the last
`min_ttl_ms` no longer fits (`/sys/kernel/mm/lru_gen/min_ttl_ms`). It is 100 on the
CachyOS kernel tested, and it killed the memory job with plenty of swap free. On a
machine short of memory that means programs closing instead of the desktop freezing.
Stage 3 should treat it as a choice for the user, not a number to optimise.

## Stage 3: what `tune` suggests

A suggestion is "likely to help" only if a test here backs it or a major distribution
ships it to everyone. The rest are "worth a try", or a choice for the user.

Measured with `tests/vm/swap.sh` on 2026-12-24 (640 MiB machines, five rounds):

| Change, with memory full | Time per memory access | So |
|---|---|---|
| zswap off, when swap is zram | -28% (-37% to -18%) | Suggested |
| `vm.page-cluster` 3 to 0, with zram | -1.8% (-4.8% to +1.4%) | Dropped, though often advised |

Not measured yet:

- `vm.swappiness`. It trades programs' memory for cached files, and the memory job uses no
  files, so it needs a job that uses both.
- lz4 against zstd, the zram size, and `vm.dirty_bytes`.
- Any of this on a real machine with 4 GB or less.

### An ordinary desktop with 4 GB

The numbers above are for one job that does nothing but use memory. `tests/vm/everyday.sh`
asks what a person would notice: a 4 GB machine with a Plasma desktop, an unmodified Arch
kernel and storage as slow as cheap eMMC, where someone opens 20 heavy tabs in Chromium,
goes round them twice, and then starts Firefox. Each setup gets its own boot.

First look on 2026-12-24, **one round, desktop in use, so not proof**:

| | disk | disk, zswap | zram, zswap | zram |
|---|---|---|---|---|
| Switch tabs, 20 open | 1.07 s | 0.62 s | 0.58 s | 0.50 s |
| Slowest switch | 14.3 s | 2.3 s | 2.2 s | 2.2 s |
| Open 20 tabs | 81 s | 68 s | 58 s | 55 s |
| Start Firefox after that | 38 s | 48 s | 21 s | 31 s |

- With 3 tabs open swap is never used, so there is nothing to gain. That row differed by
  up to 30% anyway, which shows how little one round can be trusted.
- 14 lighter tabs still fitted in 4 GB. Tabs here hold about 150 MB of made-up records.
- Two later boots of `zram` gave 0.51 s a switch and 57 s to open, but 24 to 32 s for Firefox.

Known limits: the pages are made up, the graphics are drawn by the processor, there is no
systemd in the machine, and the processor is faster than a cheap one.

## Background work: `focus`

Not one of the stages above, since it adjusts while you work and there is nothing to learn
first. The question was whether it clearly beats leaving the kernel to it.

Measured on 2026-12-24 on an i7-1260P (four fast cores of two threads, eight slow ones) in
power-saver mode, drawing 60 frames a second beside 16 compressors, two runs each:

| Background work is | Typical frame | Late frames | Processor time it got |
|---|---|---|---|
| left alone | 24 to 32 ms | 96 to 100% | 100% |
| given an equal share | 18 to 27 ms | 88 to 100% | 97% |
| marked idle | 17 to 24 ms | 76 to 100% | 95% |
| idle, and the program in use on fast cores | 17 to 19 ms | 45 to 96% | 95% |
| idle, and off one fast core | 9 to 10 ms | 0% | 94% |
| idle, and off two fast cores | 9 ms | 0% | 79 to 82% |
| idle, and on slow cores only | 8 ms | 0% | 53% |

Beside only six compressors, one free core still left 14 to 16% late and two left 0 to 4%.

- **The first measurement misled.** Beside empty loops, marking them idle was enough. Real
  work also slows the other thread of its core. A frame made of plain multiplication was
  2.4 times slower on a slow core, and one made of shifts no slower at all, so the test now
  draws with sorting, text and lookups.
- systemd sets the share. Its user session may not use the `cpuset` controller, so threads
  are moved one by one. New ones inherit their place.
- `focus` and `undo` recognise what they moved by its exact set of cores.

Known limits:

- It takes two seconds to react.
- The work held back stays off those cores even while you only read.
- A program started inside one that is held back may count fewer cores.
- Two windows side by side: only the one with the focus counts as in use.
- Measured on one laptop, with a made-up window. No game or browser yet.
- Disk and memory are not limited, only the processor.

`tests/focus.sh` checks it with real units and a stand-in for the desktop.

## Stage 4: blocking

For each module to block, write a modprobe rule:

```
install foo /usr/lib/whittle/restore foo
```

A request for `foo` then runs the helper, which logs it, applies the policy, and loads
the module with `modprobe --ignore-install foo` or refuses. No files move, so package
updates are unaffected.

- Modules that drive hardware load by themselves and are remembered.
- Modules that software asks for by name need approval. Any local user can trigger those
  requests, so restoring them freely would undo the protection.

To settle before building it:

- Does udev run `install` rules on every target distribution?
- Do thousands of rules slow down boot? Every `modprobe` reads them all.
- How does the helper ask, when it runs as root with no terminal?
- A blocked boot must recover: changes are on trial until a boot is confirmed healthy,
  and a stock boot entry ignores them.

## Working with a configuration manager

Settings live in one TOML file. A later `whittle export` will turn what was learned
into fixed settings, so a manifest can carry them and give the same result elsewhere.
