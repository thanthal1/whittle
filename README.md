# whittle

whittle learns how a Linux machine uses its kernel, then fits the kernel to it.

**This is an early version. It records, advises and measures, and makes no changes of
its own.** Memory tuning and blocking unused modules are planned in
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
| `whittle backtest` | Replays the past: what would blocking have broken, had it started after a week? |

## Record on a schedule

This user timer records every 15 minutes while you are logged in:

```bash
install -Dm644 -t ~/.config/systemd/user systemd/whittle-record.*
systemctl --user daemon-reload
systemctl --user enable --now whittle-record.timer
```

A module that is loaded and unloaded again between two samples is missed.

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
