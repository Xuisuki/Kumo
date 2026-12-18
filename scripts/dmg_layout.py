"""Finder icon layout for a read-only Kumo disk image."""
import sys
from pathlib import Path
from ds_store import DSStore

with DSStore.open(str(Path(sys.argv[1]) / ".DS_Store"), "w+") as layout:
    layout["."]["vSrn"] = ("long", 1)
    layout["."]["vstl"] = ("type", b"icnv")
    layout["."]["bwsp"] = {
        "ShowSidebar": False, "ShowToolbar": False, "ShowPathbar": False,
        "ShowStatusBar": False, "ShowTabView": False, "SidebarWidth": 0,
        "WindowBounds": "{{250, 190}, {560, 295}}",
    }
    layout["."]["icvp"] = {
        "viewOptionsVersion": 1, "backgroundType": 0, "arrangeBy": "none",
        "iconSize": 112.0, "textSize": 14.0, "labelOnBottom": True,
        "showIconPreview": True, "showItemInfo": False, "gridSpacing": 100.0,
        "gridOffsetX": 0.0, "gridOffsetY": 0.0, "scrollPositionX": 0.0, "scrollPositionY": 0.0,
    }
    layout["Kumo.app"]["Iloc"] = (145, 128)
    layout["Applications"]["Iloc"] = (415, 128)
