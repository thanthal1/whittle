"""Answers as niri does: which window is in use, and a line whenever that changes.
The process behind that window is the number in the file `focused`, or 0 for none."""

import json, os, socket, sys, threading, time
lab = sys.argv[1]
focused = lambda: int(open(f"{lab}/focused").read())
def serve(c):
    f = c.makefile("rw")
    if "EventStream" in f.readline():
        f.write('{"Ok":"Handled"}\n'); f.flush(); last = None
        while True:
            if (now := focused()) != last:
                f.write('{"WindowFocusChanged":{"id":1}}\n'); f.flush(); last = now
            time.sleep(0.02)
    pid = focused()
    f.write(json.dumps({"Ok": {"FocusedWindow": {"id": 1, "pid": pid} if pid else None}}) + "\n"); f.flush()
s = socket.socket(socket.AF_UNIX); s.bind(f"{lab}/niri.sock"); s.listen()
def answer(c):
    try: serve(c)
    except OSError: pass  # It hung up.
while True: threading.Thread(target=answer, args=(s.accept()[0],), daemon=True).start()
