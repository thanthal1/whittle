# Design

## Principles

- **Prove it.** A performance change stays only if it clearly beats run-to-run noise.
- **Undo everything.** whittle writes only its own files and saves what was there.
- **Cost nothing when idle.** A timer records, and the kernel's own module requests trigger
  the blocking. Only `focus` keeps running, and it waits for the desktop to say something.
- **Never trade security for speed.** CPU mitigations are left alone.
- **Stand alone.** It works on any distribution and knows nothing about Manifest OS.

## Stages

Each stage has a question that decides whether the next one is worth building.

| | Stage | Question | State |
|---|---|---|---|
| 1 | Record, catalog, plan | Does the set of modules in use settle within weeks? | Built, collecting data |
| 2 | Benchmarks | Can it detect a known change, such as zram on or off? | Yes for large changes. Small ones need a quiet machine |
| 3 | Memory and disk tuning, with undo | Does it clearly help a 4 GB machine over its distribution's defaults? | `tune` suggests. A first look says yes, against swap on a disk. Applying and undoing are next |
| 4 | Block modules for security | Is a wrongly blocked module easy to find and allow? | Built as `harden`, off unless configured. Not lived with yet |
| 5 | Choose a `sched_ext` scheduler | Does any beat the default on this machine? | No. `scx_flash` did in a virtual machine, and failed on a real laptop |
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
- lz4 against zstd, and the zram size.
- Any of this on a real machine with 4 GB or less.

### Large copies to slow disks

`tests/vm/copy.sh`: 2 GB of memory, a disk held to 100 MB/s and a stick to 15. A small file is
saved three times a second during a copy of 900 MB. Typical wait in ms, in two machines:

| Limit for unwritten data | Waiting to save | The copy took |
|---|---|---|
| none but the kernel's: a fifth of memory | 3463, 3008 | 9.5, 9.4 s |
| `vm.dirty_bytes` at 256 MiB, as `tune` used to suggest | 2298, 2266 | 9.4 s |
| 256 MiB for that disk alone, as in CachyOS | 1505, 1760 | 9.4 s |
| 64 MiB for everything | 718, 1083 | 9.4 s |
| 64 MiB for that disk | 831, 1120 | 9.4 s |
| **32 MiB for that disk** | 508, 497 | 9.4 s |
| 16 MiB for that disk | 288, 288 | 9.4 s |

- The wait is about what the disk needs to write that much. 32 rather than 16, so that short
  bursts still go through at once. How often that matters was not measured.
- By disk, so that a fast one beside it keeps its own. `tests/vm/disks.sh` checks that the rule
  finds a hard disk and a USB stick, and not an SSD.
- Saving on another disk was not held up by a copy to a stick either way.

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

## The program in use: `focus`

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

So the first version held background work back: idle, and off two fast cores. The next
section is why it no longer does.

`tests/focus.sh` checks `focus` with real units and a stand-in for the desktop.

### Compared with other tools

The idea is not new. Three tools already favour the program in use, and System76 Scheduler
has an add-on for niri. All three change shares or priorities, and none keeps cores free.

Measured on 2026-12-25 on the same laptop, beside 16 compressors. Each cell has the late
frames and the time the job took, as the middle of three or four rounds in rotating order:

| Setup | Power-saver, desktop in use | Performance, desktop in use | Quiet, at a steady speed |
|---|---|---|---|
| The kernel alone | 92%, 10.6 s | 75%, 7.8 s | 82%, 6.5 s |
| KDE's foreground booster: 100 times the share | 95%, 10.8 s | **0%, 8.0 s** | **0%, 6.4 s** |
| uresourced's AppBoost: 3 times the share | 95%, 11.1 s | not measured | 1%, 6.4 s |
| System76 Scheduler: background at nice 6 | 95%, 10.8 s | 0.4%, 7.7 s | 2%, 6.5 s |
| The same, and two fast cores free | **2%, 12.5 s** | 0%, 10.3 s | 0%, 7.4 s |
| The first `whittle focus` | 21%, 11.9 s | 12%, 9.5 s | 18%, 6.9 s |
| The first `whittle focus`, not counting the first 3 s | 9% | 0% | 0% |

- **A share is enough when a frame fits in what is left of a core.** The other thread of the
  core stays busy, so each frame takes about twice as long as with the core to itself: 8 or
  11 ms instead of 4 or 5, still within the 16.7 allowed. In power-saver mode it was 23
  instead of 9, which no share can mend.
- So keeping cores free is for a slow processor, or a program that needs most of each frame.
  Elsewhere it only costs the job 7 to 32%.
- **The others act at once.** They favour the program in use before anything goes wrong,
  while the first `focus` waited until it saw a busy one, which took 2.3 seconds every time.
- On a desktop in use, a round now and then is bad (up to 19% late) with any setup that keeps
  cores free. Marking the background work idle is not why: at a merely lower priority it
  happened as well.
- Beside a compile no setup differed from the kernel alone.

What this does not show: only the settings of the other tools were applied, and from the
first moment (`tests/focus-speed.sh` says how). System76 Scheduler also tunes the kernel's
scheduler, but through files that current kernels no longer have.

`tests/own-session.sh` runs a test in a session of its own, which is what lets this one work
under `whittle quiet`.

### What it does now

KDE's share acts at once and costs the job nothing, but failed in power-saver mode because
the other half of the core stayed busy, or the program landed on a slow core. Each remedy
was measured on top of that share, in power-saver mode, three rounds each:

| On top of 100 times the share | Late frames | The job took |
|---|---|---|
| nothing | 92% | 7.2 s |
| core scheduling: no one else on its core while it runs | 90% | 7.0 s |
| on fast cores only | 92% | 7.3 s |
| **core scheduling, on fast cores only** | **0.5%** | **7.2 s** |
| the job off one fast core | 5% | 7.4 s |
| the job off two fast cores | 0.2% | 8.4 s |

Neither remedy does anything alone: without the first it shares a fast core, and without the
second it has a slow one to itself. Together they do as well as setting two cores aside, and
the job keeps those whenever the program rests.

As a finished program, which has to notice the job first:

| | Kernel alone | KDE's share | `whittle focus` |
|---|---|---|---|
| Power-saver | 89%, 7.5 s | 93%, 7.4 s | 7%, 7.7 s |
| Performance | 70%, 5.1 s | 0%, 5.2 s | 1.6%, 5.5 s |

- The share is set the moment you turn to a program. The rest waits until others take a
  quarter of the processor, which it sees within a quarter to half of a second.
- A program that takes a quarter itself is not kept on the fast cores, or a build in the
  terminal in use would lose the slow ones. One started while it is kept there may still
  count fewer cores.
- Marks and places are inherited, also by what a program cuts loose. The mark is how all of
  them are found again when it ends.

### When the share is enough

Setting cores aside pays while a frame hardly fits in half a core, and costs a few late frames
otherwise. Late frames beside 16 compressors on 2026-12-25, plugged in, one to three rounds:

| | The kernel alone | The share alone | Everything, always | `whittle focus` now |
|---|---|---|---|---|
| Power-saver | not measured | 94% | 5% | 6, 5, 5% |
| Balanced | 83% | 0, 0% | 2.2% | 0.4% |
| Performance | 80, 79% | 0, 0.3, 0% | 1.4% | 0.7, 0.4, 0.9, 0.4% |

- So it looks first. The name of the power mode says nothing about a processor that is slow in
  every mode, so it times an eighth of a frame on a fast core, when others become busy and every
  ten seconds from then on. Of 30 readings in each mode, those in power-saver were 12.8 to 21.9 ms,
  in balanced 2.6 to 6.1 and in performance 2.7 to 5.3. The line is at 8.
- It is nearer to the fast ones on purpose. Taking fast cores for slow costs a percent or two,
  and the other way round nearly every frame.
- A program that needs most of each frame would gain from a core to itself on fast cores as well.
  There is no telling from outside, so `own_core = "always"` is left to the user.
- What is late now is late in the first three seconds.

### What watching costs

`tests/focus-cost.sh`, with all that it starts counted, on 2026-12-25 with 400 processes of
which 237 were the kernel's own. Two rounds each, share of one core:

| | Calm | Every core busy |
|---|---|---|
| Before | 0.36, 0.33% | 3.18, 3.35% |
| Now | 1.22, 0.22% | **0.23, 0.29%** |

These notes used to say 0.3%, which left out the programs it starts and the time under load.
In a second under load, 11 ms went to reading every process, 6 to going through all that
PipeWire has, 1.3 to threads that were placed already, and as much again to `pw-dump` itself.

- The processes are remembered. While the kernel's count of those ever started stands still,
  there is nothing new to find. Times are read only for the program in use, what shares its
  unit, and a login session with programs in it.
- `pw-dump --monitor` tells of each change once, and sleeps in between. It starts when others
  first keep the processor busy, and ends with whittle.
- What a placed or marked program starts is placed and marked from the beginning, so each
  process is seen to once, and again every tenth second in case it undid that.
- While a disk is busy it still reads what every process has read and written. That part was
  not measured.
- The 1.22% did not come back: five later readings, calm, gave 0.19 to 0.31%. Late frames were as before:
  87.5% without it, 1.6% with it.

### The disk and memory

Measured on 2026-12-25 in virtual machines with 1 GB of memory, two processors, and files and
swap on one disk held to 100 MB and 1500 requests a second. A stand-in with 44 tabs turns to
one three times a second, which takes 8 MiB of its memory and eight reads
(`tests/vm/focus-disk.sh`, middle of two rounds). Each cell has the typical and the worst wait
in milliseconds.

| Beside a job that copies and reads large files | Wait | The job did |
|---|---|---|
| nothing | 8033, 8033 | 1106 MiB |
| **the job marked idle for the disk** | **1132, 1922** | 901 MiB |
| 100 times the share, by the BFQ scheduler | 915, 1442 | 864 MiB |
| 100 times the share, by iocost, told how fast the disk is | 2, 3118 | 732 MiB |
| the same, and the job marked idle | 102, 377 | 746 MiB |
| 100 times the share, by iocost, left to guess | 7 in one round, 8181 in the other | 922 MiB |
| marked idle, with the scheduler `none` or `adios` | 6935 to 8095 | 976 to 1082 MiB |

| Beside a job that needs more memory than there is | Swap on zram | Swap on the disk |
|---|---|---|
| nothing | 66 to 72, 103 to 123 | 1271, 1272 to 1871 |
| the job gives up its own memory first (`memory.reclaim`) | 62, 123 | 111, 613 |
| the job held to half of the memory (`MemoryHigh`) | 26, 111 | 12, 509, but the job all but stops |
| softly protected (`MemoryLow`) | 80, 175 | 1271, 1271 |
| **strictly protected (`MemoryMin`)** | **11, 17** | **11, 14** |

- Marking others idle needs no root and no knowledge of the disk, so `focus` does that.
  Shares by iocost do better, but only when told how fast the disk is.
- `MemoryLow`, which other tools set, did nothing here. Why was not looked into.
- `MemoryMin` only counts if everything above the program has it too, and that takes root.
  The files in `systemd/` allow 40% for the whole session, of which the program in use may
  claim four fifths. The rest covers the desktop. What nobody claims goes to the session as
  a whole, so the system's own services have to fit in the other 60%.

`focus` itself, on a whole systemd (`tests/vm/focus.sh`, 32 tabs, six rounds each):

| | Typical | 95% | Worst | The job did |
|---|---|---|---|---|
| Beside a disk job, off | 640 | 1763 | 3258 | 1283 MiB |
| Beside a disk job, on | 158 | 1064 | 1520 | 1016 MiB |
| Beside a memory job, off | 11 | over 2700 in three rounds, under 15 in three | 2541 | 178 GiB visited |
| Beside a memory job, on | 11 | 2725 in one round, under 25 in five | 365 | 214 GiB visited |

- That one round is explained: 164 MiB of the program were swapped out before it was
  protected, 2.2 seconds after turning to it. An earlier version, which went through
  systemctl first, had a whole run of three that was no better than with it off, probably
  for the same reason.
  So the limit is now written straight to the kernel, and systemd is told after.
- How busy a disk is comes from `/proc/diskstats`. The kernel's count of time spent waiting
  is an average over the busy cores. It gave 7% for a program that did nothing but wait.
- The idle mark carries a number that `ionice` never uses, which is how they are found again.
  A program with a place in line of its own keeps it.

Known limits:

- Data that programs write is mostly sent to the disk later, by the kernel, and that does not
  wait its turn.
- Thrashing guards, as in CachyOS, may end a program before any of this matters. They were
  off for these tests.
- Beside a compile that leaves room, it costs the compile 6% for almost nothing.
- On X11 the window manager and the display server get no share of their own.
- Two windows side by side: only the one with the focus counts as in use.
- Measured on one laptop, with a made-up window. No game or browser yet.
- Where all cores are alike, or run one thread each, the parts that do not apply are left
  out. That has not been measured.

### Idle memory, put away early

The kernel swaps out what was used longest ago, but only once a program asks for memory, which
then waits. Meta's Senpai and Nexora do it ahead of time. Whether that helps was measured
first, in virtual machines with 1 GB of memory (`tests/vm/idle.sh`, middle of four rounds). A
program of 400 MB is left alone, another is in use, and one of 350 MB is opened. Times in ms:

| Swap | | To open | Worst wait in the one in use | To come back to a quarter of the idle one |
|---|---|---|---|---|
| zram | nothing | 1519 to 1601 | 21 to 36 | 28 to 38 |
| | `vm.swappiness` at 150 | 846 | 70 | 14 |
| | **put away early** | **462 to 491** | 5 to 8 | 145 to 150 |
| zswap, then a disk | nothing | 1760 | 79 | 47 |
| | put away early | 398 | 74 | **12109** |
| a slow disk | nothing | 3203 | 2447 | 2130 |
| | put away early | 389 | 676 | **12962** |

- So only with zram. zswap handed nearly all of it on to the disk at once: of 400 MB swapped
  out, 23 were still in memory. Its shrinker is on by default in the kernel used here.
- `focus` knows which program was in use when. Those that never were, such as services, are
  not touched.
- It asks for 8 MiB at a time (`memory.reclaim` with `swappiness=max`, for programs' own memory
  and no files), in a thread that only gets processor time nobody else wants.
- A program that takes back more than a quarter of what was put away must be working, and
  keeps the rest until it has been in use again.
- Not measured: real programs, a slow processor, and whether five minutes is the best choice.

### Every desktop

There is no one way to ask which window is in use, so these are tried in turn: niri's, Sway's
and Hyprland's own sockets, the two Wayland protocols for taskbars, a KWin script, a GNOME
Shell extension, and `_NET_ACTIVE_WINDOW` on X11. The Wayland protocols give only a name, which
is matched to a process. If several programs match, all of them count as in use.

`tests/desktops.sh` runs twelve real ones in a sandbox. Hyprland and COSMIC run inside another
desktop there, and for Xfce, MATE and Cinnamon it is the window manager alone.

The share is by systemd unit, and not every desktop gives each program one. Late frames after
the first 3 s, beside 16 compressors in power-saver mode, three rounds each
(`ONE=1` and `ONE=session` in `tests/focus-speed.sh`):

| Both programs in | Nothing | Everything but the share | A unit for each |
|---|---|---|---|
| one unit | 87% | 90% | **1.5%** |
| the login session | 89% | not measured | **1.0%** |

- Without the share, the rest makes it no better, and the typical frame took longer. So
  without systemd only the disk part is left.
- In the login session, moving only the program in use is not enough (84% late). The session
  and the user's units are siblings that only root can weigh, so a job left behind gets half.
  So whatever is busy in that session is moved as well, as a whole program: up to the last
  process that did not also start the program in use. The display server, window managers and
  sound servers stay.
- The request goes to systemd's private socket, as with `systemctl`. On the test laptop the
  user's systemd had dropped off the message bus, and calls to it there were never answered.

### Beside other processor schedulers

Kernels since 6.12 can have their scheduler replaced while they run (sched_ext).
`tests/vm/schedulers.sh` tries those of scx-scheds 1.1.5 in a virtual machine with four fast
cores: a window beside eight compressors, 6 to 7 seconds a run. Late frames in each run, 2026-12-25,
on battery, desktop in use:

| Scheduler | By itself | With the share | A core to itself | Both |
|---|---|---|---|---|
| the kernel's | 74, 67% | | | 8, 10, 20, 8, 11, 9% |
| `scx_flash` | 43, 43% | **0, 0, 0, 0%** | 45, 40% | 9, 5% |
| `scx_lavd` | 28, 30% | 75, 83% | 92, 93% | 98, 83% |
| `scx_cosmos` | 53, 43% | 54, 48% | | 56, 41% |
| `scx_rusty` | 55, 61% | 74, 64% | | |
| `scx_bpfland` | 70, 65% | 76, 74% | | |

- By itself, none does what `focus` does.
- `focus` as it was would have ruined `scx_lavd`. Now it looks at which one is loaded, sets the
  share alone for `scx_flash`, and nothing for the processor with any other.
  `tests/vm/focus.sh schedulers` loads and unloads two of them beneath it.
- `scx_flash` with the share never drew a late frame there, but **it failed on a real laptop**
  the same day. With four fast cores and eight slow ones, 96% of frames came late in power-saver
  mode, against 5% without it. In performance mode it was 29, 19 and 0%, against 1% or less. In
  power-saver mode it also left one of the kernel's own tasks waiting for 5.9 seconds, and
  the kernel threw it out. So whittle does not suggest it.
- The virtual machine had only fast cores, which is likely why it said otherwise. What it says of
  the others may be just as wrong for processors that mix two kinds.
- The job took 6.3 to 6.6 s with the kernel alone, 6.5 to 6.8 with `focus`, 6.5 to 6.7 with
  `scx_flash` and the share, and 6.0 to 7.3 over all.

## Battery

`whittle battery try` switches settings on and off in turns, waits 20 seconds after each change,
since the battery's own reading takes about 10 to follow, and compares the pairs. Which goes first
swaps, because the drain drifts by a third within a minute after some activity.

On the test laptop (12th-generation Intel, power-saver mode, 7.8 W, desktop left alone), five
rounds on 2026-12-25 of all it found at once: no watchdog, writing back every 15 s, deeper sleep
for PCI links, and sleep for five PCI devices.

| | As it is | With all four |
|---|---|---|
| Median drain | 7.79 W | 7.72 W |
| Difference | | -2.3% (-6.0% to +1.7%) |

- Not told apart from chance, and most of it is the first round. So `tune` suggests none of them.
- The Wi-Fi's own power saving, the screen and Bluetooth are not covered.

## Cores

`record` times each core once a day, when under a quarter of the processor is busy: the same
work on each in turns, three times 0.2 seconds. It also adds up how long heat slowed each.
`focus` goes by the measured speeds, and by the rating until there are any.

The first look, on 2026-12-25: the four fast cores of the i7-1260P were within 1 to 3% of
each other and the slow ones at 70 to 73%, so it has no golden core. Heat had slowed the fast
cores 21, 29, 50 and 46 times since startup, so the last two run hotter.

Looked at, and left alone:

| | Why |
|---|---|
| Governor and turbo | `tune` suggests a change only where they hold the processor back |
| Energy preference | A choice between speed and power. `tune` mentions it on mains power |
| Interrupts | Spread out already here, at under 200 a second for each core. `cores` shows them |
| Pinning to a golden core | None found, and the kernel already prefers those rated higher |
| Switching off the second threads | Core scheduling gives the gain without losing them for good |
| Holding a speed or limit | The hardware picks its own speed. The share of it is what was missing |

## Stage 4: blocking

`whittle harden on` writes a modprobe rule for each module to block. It logs the refusal, or
loads the module after all if the kernel was started with `whittle=off`:

```
install foo read -r c </proc/cmdline; case " $c " in *" whittle=off "*) exec modprobe --ignore-install foo;; esac; echo "whittle refused foo" >/dev/kmsg; false
```

No files move, so package updates are unaffected, and no helper has to exist for it to work.

The plan was to load blocked modules after all when they were needed. For modules that
software asks for, that would undo the protection, since any local user can cause those
requests. For drivers it would protect against nothing but the hardware that is plugged in.
So nothing is loaded behind your back: `"software"` leaves drivers alone, and `"all"` refuses
them until you allow them.

What was to be settled, tested in a virtual machine with a real kernel (`tests/vm/harden.sh`):

- **Does udev heed `install` rules?** Yes, on Arch, for a USB sound card plugged in while
  running. Other distributions have not been tried.
- **Do thousands of rules slow down boot?** No difference that could be measured. Each
  `modprobe` takes 5 ms more with 1,600 rules and 12 ms with 5,600.
- **How does it ask?** It doesn't. `harden status` shows what was refused.
- **How does a blocked boot recover?** With `whittle=off` on the kernel's command line.

A module counts as asked for by software if it has an alias that is not a hardware ID, and as
a driver's helper, which stays open, if any driver needs it. It is blocked only if no installed
kernel has reason to keep it. Modules from outside the kernel's own tree are never blocked,
since someone installed those on purpose.

## Working with a configuration manager

Settings live in one TOML file. A later `whittle export` will turn what was learned
into fixed settings, so a manifest can carry them and give the same result elsewhere.
