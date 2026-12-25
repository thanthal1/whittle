"""Uses a desktop the way a person would, and times the waiting. Runs in the machine.

Opens a few browser tabs and goes round them, then opens far more than fit in memory and
goes round those, then starts a second browser. Prints one line of JSON.
"""
import json
import os
import select
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

LIGHT, HEAVY, LAPS = 3, int(os.environ.get("TABS", 20)), 2
PAGE = "file:///test/page.html"
SCREEN = ["1366", "768"]


def until(what, ready, limit=60):
    begun = time.monotonic()
    while not ready():
        if time.monotonic() - begun > limit:
            sys.exit(f"{what} took longer than {limit} seconds")
        time.sleep(0.02)
    return time.monotonic() - begun


class Browser:
    """Chromium, over the pipe that its developer tools speak on."""

    def __init__(self):
        read_here, write_there = os.pipe()
        read_there, write_here = os.pipe()

        def pipes():
            # Moved out of the way first, in case one already has the other's number.
            a, b = os.dup2(read_there, 13), os.dup2(write_there, 14)
            os.dup2(a, 3)
            os.dup2(b, 4)

        self.process = subprocess.Popen(
            ["chromium", "--remote-debugging-pipe", "--ozone-platform=wayland", "--disable-gpu",
             "--no-first-run", "--no-default-browser-check", "--password-store=basic",
             "--start-maximized", "about:blank"],
            preexec_fn=pipes, close_fds=False, stdout=subprocess.DEVNULL)
        os.close(read_there)
        os.close(write_there)
        self.answers, self.out, self.next, self.data = read_here, write_here, 0, b""
        self.lost = 0

    def ask(self, method, session=None, **params):
        self.next += 1
        message = {"id": self.next, "method": method, "params": params}
        if session:
            message["sessionId"] = session
        os.write(self.out, json.dumps(message).encode() + b"\0")
        while True:
            answer = json.loads(self.read())
            if answer.get("method") in ("Inspector.targetCrashed", "Target.targetCrashed"):
                self.lost += 1
                raise RuntimeError("a tab was killed")
            if answer.get("id") == self.next:
                if "error" in answer:
                    raise RuntimeError(f"{method}: {answer['error']}")
                return answer["result"]

    def read(self):
        while b"\0" not in self.data:
            if not select.select([self.answers], [], [], 90)[0]:
                raise RuntimeError("the browser did not answer for 90 seconds")
            more = os.read(self.answers, 1 << 16)
            if not more:
                raise RuntimeError("the browser is gone")
            self.data += more
        message, _, self.data = self.data.partition(b"\0")
        return message

    def run(self, session, script):
        result = self.ask("Runtime.evaluate", session, expression=script, awaitPromise=True)
        if "exceptionDetails" in result:
            raise RuntimeError(str(result["exceptionDetails"]))
        return result["result"].get("value")

    def open(self, number):
        """Opens a tab and waits until its page is on the screen."""
        begun = time.monotonic()
        target = self.ask("Target.createTarget", url=f"{PAGE}?n={number}")["targetId"]
        session = self.ask("Target.attachToTarget", targetId=target, flatten=True)["sessionId"]
        while self.run(session, "document.title") != "ready":
            if time.monotonic() - begun > 90:
                state = self.run(session, "[document.title, document.visibilityState, records.length].join()")
                raise RuntimeError(f"a tab took over 90 seconds to open: {state}")
            time.sleep(0.02)
        return (target, session), time.monotonic() - begun

    def visit(self, tab):
        """Switches to a tab and waits until it has done something useful."""
        begun = time.monotonic()
        self.ask("Target.activateTarget", targetId=tab[0])
        self.run(tab[1], "comeBack()")
        return time.monotonic() - begun


def second_browser(number):
    """Starts Firefox, and waits for its page to say that it is on the screen."""
    seen = threading.Event()

    class Listen(BaseHTTPRequestHandler):
        def do_GET(self):
            seen.set()
            self.send_response(204)
            self.end_headers()

        def log_message(self, *_):
            pass

    server = HTTPServer(("127.0.0.1", 0), Listen)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    tell = f"http://127.0.0.1:{server.server_port}/"
    begun = time.monotonic()
    process = subprocess.Popen(["firefox", "--new-instance", f"{PAGE}?n={number}&mb=5&tell={tell}"],
                               env={**os.environ, "MOZ_ENABLE_WAYLAND": "1"}, stdout=subprocess.DEVNULL)
    if not seen.wait(120):
        raise RuntimeError("Firefox did not show its page")
    took = time.monotonic() - begun
    process.terminate()
    process.wait()
    return took


def memory():
    info = {l.split(":")[0]: int(l.split()[1]) // 1024 for l in open("/proc/meminfo")}
    vm = dict(l.split() for l in open("/proc/vmstat"))
    pressure = open("/proc/pressure/memory").read()
    out = {
        "available": info["MemAvailable"], "swap_used": info["SwapTotal"] - info["SwapFree"],
        "read_from_swap": int(vm["pswpin"]) // 256, "killed": int(vm["oom_kill"]),
        "waited": round(int(pressure.split("total=")[1].split()[0]) / 1e6, 1),
    }
    try:
        stat = [int(n) for n in open("/sys/block/zram0/mm_stat").read().split()]
        out["times_smaller"] = round(stat[0] / max(stat[1], 1), 1)
    except OSError:
        pass
    return out


def main():
    quiet = {"stdout": subprocess.DEVNULL}
    runtime = os.environ["XDG_RUNTIME_DIR"]
    os.environ.update(XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="KDE", KDE_FULL_SESSION="true",
                      KDE_SESSION_VERSION="6", XDG_CONFIG_DIRS="/etc/xdg")
    subprocess.Popen(["kwin_wayland", "--virtual", "--width", SCREEN[0], "--height", SCREEN[1],
                      "--no-lockscreen", "--socket", "wayland-0"], **quiet)
    until("The desktop", lambda: os.path.exists(f"{runtime}/wayland-0"))
    os.environ.update(WAYLAND_DISPLAY="wayland-0", QT_QPA_PLATFORM="wayland")
    # For what D-Bus starts, which otherwise finds no screen.
    subprocess.run(["dbus-update-activation-environment", "--all"], check=True)
    shell = subprocess.Popen(["plasmashell", "--no-respawn"], stdout=sys.stderr, env={**os.environ, "QT_LOGGING_RULES": "*.debug=false", "QT_FORCE_STDERR_LOGGING": "1"})
    time.sleep(6)
    if shell.poll() is not None:
        sys.exit(f"plasmashell stopped with {shell.returncode}")
    result = {"setup": sys.argv[1], "idle": memory()}
    print("desktop up", result["idle"], flush=True)

    browser = Browser()
    try:
        tabs, opening = [], []

        def fill(count):
            while len(tabs) < count:
                tab, took = browser.open(len(tabs))
                tabs.append(tab)
                opening.append(took)

        def laps():
            took = [browser.visit(tab) for _ in range(LAPS) for tab in tabs]
            print(" ".join(f"{t:.2f}" for t in took), flush=True)
            return took

        fill(LIGHT)
        result["light"], result["light_memory"] = laps(), memory()
        print("light", result["light_memory"], flush=True)
        fill(HEAVY)
        result["opening"] = opening
        print("opening", " ".join(f"{t:.2f}" for t in opening), memory(), flush=True)
        result["heavy"], result["heavy_memory"] = laps(), memory()
        print("heavy", result["heavy_memory"], flush=True)
        result["second"] = second_browser(99)
        result["end_memory"] = memory()
        print("second", result["second"], result["end_memory"], flush=True)
    except RuntimeError as e:
        result["failed"] = str(e)
    print("RESULT " + json.dumps(result), flush=True)


main()
