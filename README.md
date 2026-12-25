# whittle

whittle learns how a Linux machine uses its kernel, then fits the kernel to it.

**This is an early version. It records, advises and measures, and changes nothing unless
you turn on `whittle focus` or run `whittle quiet`, which both undo themselves.** Memory tuning and blocking unused modules are planned in
[docs/DESIGN.md](docs/DESIGN.md).

## Try it

```bash
cargo install --path . --root ~/.local
whittle record
whittle plan
```

If your shell can't find `whittle`, `~/.local/bin` is not on your `PATH`: run it as
`~/.local/bin/whittle`.

It needs no root. What it learns stays in `~/.local/state/whittle`, and nothing is
sent anywhere.

| Command | What it does |
|---|---|
| `whittle record` | Notes the loaded modules, hardware IDs and pressure right now |
| `whittle status` | Shows what it has learned, and how much time was lost waiting on CPU, memory and disk |
| `whittle plan` | Shows which modules could be blocked. `--list` names them, `--json` gives every reason |
| `whittle why <module>` | Explains one module. Also takes an alias or a hardware ID |
| `whittle tune` | Suggests memory and swap settings to try, and why. Changes nothing |
| `whittle focus on` | Keeps the program you are using smooth while others work. See below |
| `whittle backtest` | Replays the past: what would blocking have broken, had it started after a week? |

## Record on a schedule

This user timer records every 15 minutes while you are logged in:

```bash
install -Dm644 -t ~/.config/systemd/user systemd/whittle-record.*
systemctl --user daemon-reload
systemctl --user enable --now whittle-record.timer
```

A module that is loaded and unloaded again between two samples is missed.

## Keep the program in use smooth

```bash
whittle focus on        # until you log out
whittle focus status    # what is held back right now
whittle focus off
```

When a program you aren't using takes a quarter of the processor or more for two seconds,
whittle holds it back: it gets what the others leave, and stays off one or two of the
fastest cores. Switch to it and it is let go at once.

On a 12-core laptop, a window drawing 60 frames a second beside a job that kept every core
busy (`tests/focus-speed.sh`, middle of three or four rounds each):

| | Late frames, off | On | The job took |
|---|---|---|---|
| Power-saver mode | 92% | 21%, or 9% once it has reacted | 12% longer |
| Performance mode | 75% | 12%, or 0% once it has reacted | 22% longer |

Beside a lighter compile there was nothing to gain: 3% came late either way, and the
compile took 5% longer.

**Other tools can be the better choice.** KDE's foreground booster and System76 Scheduler
only give the program in use a bigger share. In performance mode that alone was enough: 0%
came late from the first moment, and the job lost next to nothing. In power-saver mode it
did nothing, with over 90% still late. See
[docs/DESIGN.md](docs/DESIGN.md#compared-with-other-tools).

- **Left alone:** the program in use and everything it started, such as a build in the
  terminal you are watching, and anything playing or recording sound.
- **Undone** when it stops for any reason, even if it is killed. It needs no root.
- **Only on the niri desktop so far.** It has to know which window is in use.
- **Only your own programs.** System services, such as Docker containers, are not held back.

To have it on whenever you log in:

```bash
install -Dm644 -t ~/.config/systemd/user systemd/whittle-focus.service
systemctl --user daemon-reload
systemctl --user enable --now whittle-focus
```

## Measure a change

`whittle bench` runs small jobs under two setups in turns, and says whether the
difference is real or just noise.

| Job | Stands in for |
|---|---|
| `memory` | Switching between programs when memory is full |
| `open` | Opening files that are not in memory yet |
| `save` | Saving a small file during a large copy |
| `respond` | Drawing smoothly while every core is busy |
| `start` | Starting small programs |

First see how small a change this machine can show, by comparing it with itself. All
jobs with ten rounds take five to six minutes:

```bash
whittle bench check
```

Then compare two settings. A should be what you have now: it is put back at the end,
even after an error or Ctrl-C. System settings need root, which `whittle quiet` provides:

```bash
whittle quiet -- whittle bench ab open --a 'echo 128 >/sys/block/sda/queue/read_ahead_kb' --b 'echo 512 >/sys/block/sda/queue/read_ahead_kb'
```

For setups that need a restart, such as another kernel, save runs from at least two
boots of each (three or more is better) and compare them:

```bash
whittle bench run --as stock
whittle bench compare stock tuned
```

- On a busy desktop only very large changes stand out. Use `whittle quiet`, below.
- The `memory` job runs in a 256 MiB box, so the rest of the machine doesn't notice.
  `--fill-ram` uses all free memory instead. Use that to compare zram with anything
  else: the kernel doesn't count what zram holds as part of the box.
- `open` keeps a 256 MiB file in the state directory. `save` writes 64 MiB each time.

## Measure without interference

`whittle quiet` freezes everything else for a while, so nothing gets in the way:

```bash
whittle quiet                              # runs `whittle bench check`
whittle quiet -- whittle bench run --as stock
whittle quiet --as-me -- ./my-test.sh      # as you, in this folder, instead of as root
whittle quiet --shell                      # look around, and type exit to leave
whittle quiet --dry-run                    # show what it would do
```

The screen switches to a text console. The desktop, programs, containers and virtual
machines stop where they are, and the CPU is held at a steady speed with turbo off. When
the command ends, everything carries on and the results appear in your terminal.

- **Leaving early:** press Ctrl-C on the text screen. It also ends by itself after 30
  minutes, or `--limit`.
- **If something goes wrong,** systemd puts everything back, even if whittle is killed.
  Nothing is stored on disk, so holding the power button always gets you a normal start.
- **Save your work anyway.** Network connections and calls may drop, clocks inside virtual
  machines fall behind, and your screen may lock when you return.
- Frozen programs keep their memory. Close big ones before testing with `--fill-ram`.
- It runs commands as root unless given `--as-me`, and asks through sudo. Root's results saved with `bench run` go to
  `/var/lib/whittle`: compare them with `whittle --state /var/lib/whittle bench compare`.

## Settings

Optional, in `~/.config/whittle/config.toml`:

```toml
keep = ["sctp", "snd_usb*"]  # never propose blocking these
block = ["firewire*"]        # propose blocking these even if used
learn_days = 14              # days to record before a plan counts as ready
quiet_days = 5               # of those, days at the end with nothing new
```

`block` never removes something a kept module depends on. Storage, common
filesystems, input, graphics, basic networking, firewall and cryptography modules
are protected by [data/protected.toml](data/protected.toml).

## What to expect

Blocking modules makes less kernel code reachable by an attacker. It does not make a
machine faster, because a module that isn't loaded costs nothing. Speed is the job of
the later stages, mostly on machines that run short of memory.
