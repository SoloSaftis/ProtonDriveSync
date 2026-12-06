#!/usr/bin/env python3
"""Makes the sync-state pictures from the app icon (data/icons/apps) and the
state emblems (data/icons/emblem-protonsync-*.svg):

- data/icons/status/<state>.svg: the icon with the state's badge in the lower
  right corner, rendered to data/icons/<state>.png (256 px) for Dolphin's
  Places entry and folder icons;
- data/icons/tray/<state>-<size>.png: the tray pictures: the icon with the
  state's badge (a green check when everything is synced), drawn larger than
  in the status pictures so it can be read at tray size;
- data/icons/apps/<size>/io.github.solosaftis.ProtonDriveSync.png: the app icon
  as pictures for the fixed-size icon folders (hicolor/<size>x<size>/apps). A
  desktop shell that started before the icon was first installed only knows
  the icon folders that existed then, which usually are the fixed-size ones.

The app icon is nested as it is (its own viewBox, gradients and ids), so any
square SVG icon works. Needs rsvg-convert."""

import re
import subprocess
from pathlib import Path

top = Path(__file__).resolve().parent.parent
icons = top / "data" / "icons"
STATES = ("synced", "syncing", "failed", "paused")
TRAY_SIZES = (32, 64, 128)
APP_SIZES = (16, 22, 24, 32, 48, 64, 128, 256)
APP_NAME = "io.github.solosaftis.ProtonDriveSync"


def svg_parts(text: str) -> tuple[str, str]:
    """The viewBox and the inner content of an <svg> document."""
    root = re.search(r"<svg\b([^>]*)>(.*)</svg>", text, re.S)
    attrs, body = root.group(1), root.group(2).strip()
    box = re.search(r'viewBox="([^"]+)"', attrs)
    if box:
        return box.group(1), body
    w = re.search(r'width="([\d.]+)', attrs).group(1)
    h = re.search(r'height="([\d.]+)', attrs).group(1)
    return f"0 0 {w} {h}", body


def render(svg: Path, png: Path, size: int) -> None:
    subprocess.run(["rsvg-convert", "-w", str(size), "-h", str(size), "-o", str(png), str(svg)], check=True)


app_svg = icons / "apps" / f"{APP_NAME}.svg"
app_box, app_body = svg_parts(app_svg.read_text())
for size in APP_SIZES:
    (icons / "apps" / str(size)).mkdir(exist_ok=True)
    render(app_svg, icons / "apps" / str(size) / f"{APP_NAME}.png", size)
print("made app pictures")
app = f'<svg x="0" y="0" width="256" height="256" viewBox="{app_box}">{app_body}</svg>'

(icons / "status").mkdir(exist_ok=True)
(icons / "tray").mkdir(exist_ok=True)
for state in STATES:
    emblem_box, emblem_body = svg_parts((icons / f"emblem-protonsync-{state}.svg").read_text())
    badge = f'<svg x="134" y="134" width="120" height="120" viewBox="{emblem_box}">{emblem_body}</svg>'
    # at tray size (22-32 px) the badge needs more room to be readable
    tray_badge = f'<svg x="106" y="106" width="150" height="150" viewBox="{emblem_box}">{emblem_body}</svg>'
    for name, parts in ((f"status/{state}.svg", [app, badge]),
                        (f"tray/{state}.svg", [app, tray_badge])):
        out = icons / name
        out.write_text(
            '<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">\n'
            + "\n".join(parts) + "\n</svg>\n"
        )
    render(icons / "status" / f"{state}.svg", icons / f"{state}.png", 256)
    for size in TRAY_SIZES:
        render(icons / "tray" / f"{state}.svg", icons / "tray" / f"{state}-{size}.png", size)
    print("made", state)
