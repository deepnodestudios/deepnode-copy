#!/usr/bin/python3
"""A small window to drag files out of, as from a file manager: drag_source.py FILE..."""
import pathlib
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk

uris = [pathlib.Path(name).resolve().as_uri() for name in sys.argv[1:]]
window = Gtk.Window(title="drag source", type=Gtk.WindowType.POPUP)
window.move(5, 5)
window.set_default_size(90, 60)
box = Gtk.EventBox()
box.add(Gtk.Label(label="drag"))
box.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, [], Gdk.DragAction.COPY)
box.drag_source_add_uri_targets()
box.connect("drag-data-get", lambda _w, _c, data, _i, _t: data.set_uris(uris))
box.connect("drag-end", lambda *_: print("drag ended", flush=True))
window.add(box)
window.show_all()
Gtk.main()
