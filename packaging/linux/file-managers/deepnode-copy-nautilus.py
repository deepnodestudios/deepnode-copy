# Nautilus extension that adds selected local items to DeepNode Copy's list.

import os
import shutil
import subprocess

import gi

# Support both nautilus-python 4.0 (GNOME 43+) and 3.0 (older GNOME).
try:
    gi.require_version("Nautilus", "4.0")
    _NAUTILUS_4 = True
except ValueError:
    gi.require_version("Nautilus", "3.0")
    _NAUTILUS_4 = False

from gi.repository import GObject, Nautilus

_LABEL_EN = "Copy or move with DeepNode Copy"
_LABEL_TR = "DeepNode Copy ile kopyala veya taşı"


def _menu_label():
    # Match GNU gettext precedence so Turkish desktops get the Turkish entry.
    lc_all = os.environ.get("LC_ALL", "")
    if lc_all in ("C", "POSIX"):
        return _LABEL_EN

    candidates = []
    language = os.environ.get("LANGUAGE", "")
    if language:
        candidates.extend(part for part in language.split(":") if part)
    for var in ("LC_ALL", "LC_MESSAGES", "LANG"):
        value = os.environ.get(var, "")
        if value:
            candidates.append(value)

    if candidates:
        primary = candidates[0].lower()
        if primary == "tr" or primary.startswith(("tr_", "tr-", "tr.")):
            return _LABEL_TR
    return _LABEL_EN


class DeepNodeCopyMenuProvider(GObject.GObject, Nautilus.MenuProvider):
    def _build_items(self, files):
        if not files:
            return []

        paths = []
        for file_info in files:
            location = file_info.get_location()
            if location is None:
                continue
            path = location.get_path()
            if path:
                paths.append(path)

        if not paths:
            return []

        label = _menu_label()
        item = Nautilus.MenuItem(
            name="DeepNodeCopy::CopyOrMove",
            label=label,
            tip=label,
            icon="deepnode-copy",
        )
        item.connect("activate", self._on_activate, paths)
        return [item]

    # API 4.0 dropped the window parameter from get_file_items.
    if _NAUTILUS_4:

        def get_file_items(self, files):
            return self._build_items(files)

    else:

        def get_file_items(self, _window, files):
            return self._build_items(files)

    def _on_activate(self, _menu_item, paths):
        binary = shutil.which("deepnode-copy") or "/usr/bin/deepnode-copy"
        try:
            # Pass paths directly as argv entries; never invoke a shell.
            subprocess.Popen(
                [binary, *paths],
                start_new_session=True,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except OSError:
            pass
