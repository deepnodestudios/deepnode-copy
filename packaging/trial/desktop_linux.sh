#!/usr/bin/env bash
# With the installed program on a screen of its own (DISPLAY): are files taken that are dragged on
# the window, and does the entry in the menu of the file managers pass them on?
set -uo pipefail
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
out="$1"
mkdir -p "$out" /tmp/files
echo one > "/tmp/files/first file.txt"; echo two > "/tmp/files/ikinci dosya ğüş.txt"
log=~/.local/share/deepnode-copy/engine.log

echo "== drag"
deepnode-copy > /dev/null 2>&1 & sleep 5
/usr/bin/python3 "$here/drag_source.py" "/tmp/files/first file.txt" "/tmp/files/ikinci dosya ğüş.txt" & sleep 3
xdotool mousemove 40 30; sleep 0.5; xdotool mousedown 1
for step in $(seq 1 30); do xdotool mousemove $((40 + step * 22)) $((30 + step * 17)); sleep 0.05; done
sleep 1; import -window root "$out/drag-over.png"
xdotool mouseup 1; sleep 3; import -window root "$out/drag-dropped.png"
pkill -f drag_source.py; pkill -x deepnode-copy; sleep 2

echo "== nemo"
: > "$log"
nemo /tmp/files > "$out/nemo.txt" 2>&1 & sleep 10
import -window root "$out/nemo.png"
window="$(xdotool search --onlyvisible --class nemo | tail -1)"
xdotool windowactivate --sync "$window"; sleep 1; xdotool key ctrl+a; sleep 1; xdotool key Menu; sleep 2
import -window root "$out/nemo-menu.png"
# The second entry, after "Open With".
xdotool key Down; sleep 0.3; xdotool key Down; sleep 1; import -window root "$out/nemo-chosen.png"; xdotool key Return; sleep 5
import -window root "$out/nemo-after.png"
grep "command line args\|Command line args" "$log" | cut -c1-300
pkill -x nemo; pkill -x deepnode-copy; sleep 1

echo "== nautilus extension"
/usr/bin/python3 - <<'PY'
import gi, importlib.util
for version in ("4.0", "3.0"):
    try:
        gi.require_version("Nautilus", version); break
    except ValueError: pass
from gi.repository import Gio, Nautilus
spec = importlib.util.spec_from_file_location("ext", "/usr/share/nautilus-python/extensions/deepnode-copy.py")
module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
started = []
module.subprocess.Popen = lambda args, **_: started.append(args)
class File:
    def __init__(self, path): self.path = path
    def get_location(self): return Gio.File.new_for_path(self.path)
files = [File("/tmp/files/first file.txt"), File("/tmp/files/ikinci dosya ğüş.txt")]
provider = module.DeepNodeCopyMenuProvider()
items = provider.get_file_items(files) if version == "4.0" else provider.get_file_items(None, files)
items[0].emit("activate")
print("NAUTILUS", version, items[0].get_property("label"), started)
PY
