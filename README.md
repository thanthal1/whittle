# whittle

whittle learns how a Linux machine uses its kernel, then fits the kernel to it. It keeps the
program you are using smooth while others work, suggests settings that suit the machine, and
can refuse kernel modules it never needed. Every claim comes with the test behind it, and with
what it costs.

What to expect, against the same system without it:

| When | Without | With whittle | |
|---|---|---|---|
| Every core is busy: frames that come late | 88% | **2%** | laptop |
| A program needs more memory than there is: slow waits in another | 1.2 to 3.1 s | **0.02 s** | virtual machine, 1 GB, after a [one-time setup](#keep-the-program-in-use-smooth) with root |
| Memory is full: opening a program | 0.96 s | **0.38 s** | virtual machine, 1 GB |
| A large copy to a slow disk: saving a small file | 3.0 to 3.5 s | **0.5 s** | virtual machine, 2 GB |
| Little is going on | | the same | |

It helps when a machine is short of something, so mostly older and cheaper ones. The programs in
these tests are stand-ins, over two to six rounds each. Background work takes about 3% longer
meanwhile in power-saver mode, and whittle itself 0.3% of one core at most in most readings.

**This is an early version. It records, advises and measures, and changes nothing until you
ask it to:** with `whittle focus` or `whittle quiet`, which undo themselves, or with
`whittle harden`, which stays until you turn it off. Applying memory settings is planned in
[docs/DESIGN.md](docs/DESIGN.md).

## Try it

You need Linux, git and a recent [Rust](https://rustup.rs). It was built with 1.100.

```bash
git clone https://github.com/thanthal1/whittle
cd whittle
cargo install --locked --path . --root ~/.local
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
| `whittle cores` | Shows how fast each core proves to be, how often heat slows it, and what it does |
| `whittle tune` | Suggests processor, memory, swap and disk settings to try, and why. Changes nothing |
| `whittle battery` | Shows what drains the battery, and settings that might save power. `try` measures whether they do |
| `whittle focus on` | Keeps the program you are using smooth while others work. See below |
| `whittle harden on` | Refuses to load modules that were never needed, for security. Off unless configured. See below |
| `whittle backtest` | Replays the past: what would blocking have broken, had it started after a week? |

## Record on a schedule

This user timer records every 15 minutes while you are logged in:

```bash
install -Dm644 -t ~/.config/systemd/user systemd/whittle-record.*
systemctl --user daemon-reload
systemctl --user enable --now whittle-record.timer
```

Without systemd, add this line with `crontab -e` instead:

```
*/15 * * * * $HOME/.local/bin/whittle record
```

A module that is loaded and unloaded again between two samples is missed.

Once a day, when little is going on, it also times each core for half a second. Cores that are
rated the same can still differ, and `whittle cores` points out any that prove faster.

## Keep the program in use smooth

```bash
whittle focus on        # until you log out
whittle focus status    # what it is doing right now
whittle focus off
```

The program you are using goes first:

- It gets a hundred times the usual share of the processor, from the moment you turn to it.
- While others are busy and cores are slow, nothing else runs on the other half of its core,
  and it stays on the fast cores. A program that is busy itself may use them all. It times a
  bit of work to see how slow they are: in a power-saving mode, or on a cheap processor.
- While the disk is busy, others that read or write a lot wait their turn.
- If you allow it, its memory stays put when memory runs short, and others are swapped out
  instead.
- While memory gets short, what you left at least five minutes ago is compressed early, so
  the next program you open doesn't have to wait for room. Only where all swap is zram.

For the processor, others get all that it leaves. On a 12-core laptop, a window drawing 60
frames a second beside a job that kept every core busy (`tests/focus-speed.sh`, middle of
three or four rounds each):

| | Late frames: nothing | KDE's booster | `whittle focus` | The job took |
|---|---|---|---|---|
| Power-saver mode | 89% | 93% | **7%**, or 1% once it has reacted | 3% longer |
| Performance mode | 79% | **0%** | 0.4%, or **0%** once it has reacted | no longer |

Beside a lighter compile there is little to gain: 3% came late without it and 2% with it, and
the compile took 6% longer. How this was arrived at, and how other tools compare, is in
[docs/DESIGN.md](docs/DESIGN.md#the-program-in-use-focus).

The disk and memory parts are for machines with slow storage or little memory. In a virtual
machine with 1 GB of memory and storage as slow as cheap eMMC, a stand-in for a program with
32 tabs turned to one of them three times a second (`tests/vm/focus.sh`, middle of six rounds):

| Beside | Wait for a tab: nothing | `whittle focus` | The job got done |
|---|---|---|---|
| a job copying and reading large files | 0.64 s, at worst 3.3 s | **0.16 s, at worst 1.5 s** | 21% less |
| a job that needs more memory than there is | 0.01 s, at worst 2.5 s | 0.01 s, **at worst 0.4 s** | no less |

- On a fast SSD there is next to nothing to gain: 3 ms at worst without it, and 2 ms with it.
- What was swapped out before you turned to a program still has to come back. That happened
  in one of the six rounds, which was as slow as without.
- The disk part needs the `mq-deadline` or `bfq` scheduler, which is usual for everything but
  NVMe. `none` and `adios` take no notice.

Putting idle programs' memory away early, in the same kind of machine with swap on zram. A
program of 400 MB was left alone, another was in use, and one of 350 MB was opened
(`tests/vm/focus.sh idle`, middle of four rounds each):

| | Nothing | `whittle focus` |
|---|---|---|
| Opening the new program | 0.96 s | **0.38 s** |
| Coming back to the one left alone | 0.05 s | 0.16 s |

- It begins once less than a third of memory can be had, or less than 2 GB on larger machines.
  With more to spare than that, it does nothing.
- It takes three quarters of a program's memory at most, and stops with one that keeps taking
  it back, such as a build in the background. It needs no root.
- It makes no extra room in the end: the kernel would compress the same memory, only later.
- With swap on a disk, or zswap, coming back could take 12 seconds, so there it is left out.

Protecting memory needs root, once. This lets a program in use keep up to a third of it:

```bash
for unit in user.slice user-.slice; do sudo install -Dm644 systemd/focus-memory-slice.conf /etc/systemd/system/$unit.d/whittle.conf; done
```

```bash
sudo install -Dm644 systemd/focus-memory-service.conf /etc/systemd/system/user@.service.d/whittle.conf
```

Then restart. To take it back, delete those three files.

- **Everything you started from it counts as well,** such as a build in the terminal you are
  watching. Programs playing or recording sound get the same share.
- **Undone** when it stops for any reason, even if it is killed. Only protecting memory needs
  root, and only once.
- **What it costs:** 0.2 to 0.3% of one core and about 6 MB of memory, and 8 more for
  PipeWire's `pw-dump` once others have been busy. `tests/focus-cost.sh` measures it on your machine.

### On which desktops

It has to know which window is in use, and each desktop has its own way to tell. Tested by
opening and closing windows on the real thing, without a screen (`tests/desktops.sh`):

| Desktop | Tested with |
|---|---|
| niri | in daily use |
| Sway, Hyprland | the same |
| KDE Plasma | KWin on Wayland |
| GNOME | GNOME Shell 51. Run `whittle focus gnome` once, then log out and in: it needs an extension |
| COSMIC, labwc, Wayfire | the same |
| Xfce, MATE, Cinnamon, i3, Openbox | their window managers on X11: xfwm4, marco, muffin, i3, openbox |

Others should work if they are on X11 with a usual window manager, or on Wayland with a
protocol for taskbars. Where nothing works, `whittle focus on` says what it tried.

- **Many lighter desktops run every program in the login session itself.** There whittle
  gives the program in use a systemd unit of its own, and busy ones too, as GNOME and KDE
  do for all. In such a session late frames went from 89% to 1%, and the job took 6%
  longer. Those programs then end when you log out, even if started with `nohup`, unless
  you have run `loginctl enable-linger`.
- **Without systemd** only the disk part works.
- **With another processor scheduler loaded** (sched_ext, as CachyOS offers), whittle holds back.
  Beside `scx_flash` it only sets the share, and beside any other it leaves the processor
  alone, since doing more made them worse. Disk and memory work as usual.

### At every login

```bash
install -Dm644 -t ~/.config/systemd/user systemd/whittle-focus.service
systemctl --user daemon-reload
systemctl --user enable --now whittle-focus
```

That is for desktops that tell systemd when they have started, such as GNOME, KDE and niri.
If it isn't on after you log in again, use this instead, which Xfce, MATE, Cinnamon and most
others heed:

```bash
systemctl --user disable whittle-focus
install -Dm644 -t ~/.config/autostart systemd/whittle-focus.desktop
```

On plain window managers, put `~/.local/bin/whittle focus on` in their startup file.

## Don't wait behind large copies

Linux lets a fifth of memory fill with data that still has to be written. On a slow disk,
whatever saves next waits behind that. This rule allows 32 MiB for hard disks, eMMC and SD
cards, and 16 for USB sticks, and leaves SSDs alone:

```bash
sudo install -Dm644 -t /etc/udev/rules.d systemd/90-whittle-slow-disks.rules
```

It counts for disks that appear after that, so restart for those built in. In a virtual
machine with 2 GB of memory and storage as slow as cheap eMMC (`tests/vm/copy.sh`, two rounds):

| | Before | With the rule |
|---|---|---|
| Saving a small file during a large copy | 3.0 to 3.5 s | **0.5 s** |
| The copy itself | 9.4 s | 9.4 s |
| A 180 MB copy to a stick says it is done after | 0.1 of 12.6 s | 11.3 of 12.5 s |

Programs that write a lot at once then wait for the disk sooner. To take it back, delete
`/etc/udev/rules.d/90-whittle-slow-disks.rules` and restart.

## Find out what saves battery

Lists of power settings are long, and what they save depends on the machine. This lists the ones
that are not at their saving value, then measures them on battery, in turns with how it is now:

```bash
whittle battery
```

```bash
sudo whittle battery try
```

That takes six minutes, in which the computer should be left alone, and puts everything back.
Name a setting to try it by itself. On the laptop whittle is developed on, four settings
together made 2.3% less, give or take 4, which is no more than chance would do. So it says to
leave them. It can miss savings of a few percent.

## Refuse modules this machine never needed

This is for security, not speed. Linux loads many modules just because a program asks, and
rarely used ones are a common source of security holes. It is off until you choose how much
to block, in `~/.config/whittle/config.toml`:

```toml
harden = "software"
```

| | Blocks | New hardware |
|---|---|---|
| `"software"` | What any program could have loaded by asking, such as old network protocols and filesystems | Works |
| `"all"` | Drivers for hardware never seen here too | Stays off until you allow its driver |

```bash
whittle harden on --print           # show the rules, change nothing
whittle harden on --until-restart   # try it
whittle harden on                   # keep it
whittle harden status               # what is blocked, and what was refused since startup
whittle harden allow sctp           # let one load again
whittle harden off
```

- It waits until 14 days have been recorded, 5 of them with nothing new, unless given
  `--now`. What is loaded now, protected or needed by either stays allowed.
- **If something stops working,** `whittle harden status` names what was refused. If the
  machine won't start properly, add `whittle=off` to the kernel's command line in the boot
  menu, and nothing is blocked for that start.
- It covers the kernels that are installed. Run `whittle harden on` again after installing a
  new one, to block what is new in it.
- It is one file, `/etc/modprobe.d/whittle.conf`, and asks for root through sudo, doas or
  run0. On NixOS and others where `/etc` can't be written, put what `--print` shows in your
  configuration.
- **It does not stop root,** who can load any module file directly. To rule that out as
  well, look at the kernel's `modules_disabled` and lockdown settings.
- Modules already loaded stay loaded.

On an Arch laptop with 12 cores `"software"` blocks 368 modules and `"all"` about 5,600.
Starting up took no longer in a virtual machine, though each `modprobe` takes 5 to 12 ms more.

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
harden = "software"          # let `whittle harden on` block these. Or "all"
put_away_after = 5           # minutes until focus compresses what you left. 0 for never
own_core = "auto"            # a core to itself for the program in use: while cores are slow.
                             # "always" can suit a game that needs most of each frame. Or "never"
```

`block` never removes something a kept module depends on. Storage, common
filesystems, input, graphics, basic networking, firewall and cryptography modules
are protected by [data/protected.toml](data/protected.toml).

## What to expect

Blocking modules makes less kernel code reachable by an attacker. It does not make a
machine faster, because a module that isn't loaded costs nothing. Speed is the job of
`focus` and of memory tuning, mostly on machines that are busy or run short of memory.

## License

[MIT](LICENSE)
