"""Lists the files of some installed packages and everything they need, for the image."""
import os
import re
import sys

DB = "/var/lib/pacman/local"
# Made on this machine by package hooks, so no package lists them.
MADE_HERE = [
    "etc/ld.so.cache", "etc/ssl", "etc/ca-certificates/extracted", "usr/lib/locale/locale-archive",
    "usr/share/mime", "usr/share/glib-2.0/schemas/gschemas.compiled", "usr/lib/gdk-pixbuf-2.0",
    "usr/share/icons/hicolor/icon-theme.cache", "usr/share/applications/mimeinfo.cache",
]
SKIP = re.compile(r"(usr/share/(doc|man|info|gtk-doc|help)|usr/include|usr/lib/modules|boot|var|home|root)/|.*\.a$")

packages, provider = {}, {}
for entry in os.listdir(DB):
    try:
        text = open(f"{DB}/{entry}/desc").read() + "\n\n"
    except NotADirectoryError:
        continue
    fields = {k: v.split("\n") for k, v in re.findall(r"%(\w+)%\n(.*?)\n\n", text, re.S)}
    name = fields["NAME"][0]
    packages[name] = entry, fields.get("DEPENDS", [])
    for p in [name, *fields.get("PROVIDES", [])]:
        provider.setdefault(re.split("[<>=]", p)[0], name)

todo, wanted = sys.argv[1:], set()
for name in todo:
    if name not in provider:
        sys.exit(f"{name} is not installed")
while todo:
    name = provider.get(re.split("[<>=]", todo.pop())[0])
    if name and name not in wanted:
        wanted.add(name)
        todo += packages[name][1]

paths = set()
for name in wanted:
    text = open(f"{DB}/{packages[name][0]}/files").read()
    paths.update(text.split("%BACKUP%")[0].split("\n")[1:])
for made in MADE_HERE:
    paths.add(made)
    for folder, _, files in os.walk(f"/{made}"):
        paths.update(os.path.join(folder, f)[1:] for f in files)
for path in sorted(paths):
    path = path.rstrip("/")
    # Leaves out what only root may read, which nothing here needs.
    full = f"/{path}"
    if path and not SKIP.match(path + ("/" if os.path.isdir(full) else "")) and os.path.lexists(full):
        if os.path.islink(full) or os.access(full, os.R_OK):
            print(path)
