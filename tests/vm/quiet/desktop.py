"""Stands in for a desktop: owns the screen the way a real one does, counts so the test
can see whether it is running, and runs commands left for it, as a terminal would."""
import fcntl, os, signal, struct, subprocess, time

VT_SETMODE, VT_RELDISP, VT_PROCESS, VT_ACKACQ = 0x5602, 0x5605, 1, 2
tty = os.open("/dev/tty1", os.O_RDWR | os.O_NOCTTY)


def give_up(*_):
    # A desktop that hangs never answers.
    if not os.path.exists("/run/stubborn"):
        fcntl.ioctl(tty, VT_RELDISP, 1)


signal.signal(signal.SIGUSR1, give_up)
signal.signal(signal.SIGUSR2, lambda *_: fcntl.ioctl(tty, VT_RELDISP, VT_ACKACQ))
fcntl.ioctl(tty, VT_SETMODE, struct.pack("bbhhh", VT_PROCESS, 0, signal.SIGUSR1, signal.SIGUSR2, 0))

count, job = 0, None
while True:
    count += 1
    with open("/run/count/desktop", "w") as f:
        f.write(str(count))
    if job is None and os.path.exists("/run/command"):
        os.rename("/run/command", "/run/command.taken")
        with open("/run/output", "w") as out:
            job = subprocess.Popen(["sh", "/run/command.taken"], stdout=out, stderr=out)
    if job and job.poll() is not None:
        with open("/run/status.new", "w") as f:
            f.write(str(job.returncode))
        os.rename("/run/status.new", "/run/status")
        job = None
    time.sleep(0.02)
