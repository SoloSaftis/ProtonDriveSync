"""Draws made-up "photos" for the demo Drive (scripts/screenshots.sh):
simple landscapes of sky, sun, hills and water, so pictures of the Photos page
show no real photo. Writes them to DEMO_REMOTE/photos/ with photos.json (when
each was "taken", and the albums), and sharing.json (made-up people at
example.com) for the Share window. Needs Pillow."""

import json
import os
import random
import sys
from datetime import datetime, timedelta, timezone

from PIL import Image, ImageDraw, ImageFilter

REMOTE = os.environ["DEMO_REMOTE"]
W, H = 1200, 900

# (sky top, sky bottom, sun, far hills, near hills, water or None)
PALETTES = [
    ((255, 170, 120), (255, 226, 170), (255, 245, 210), (186, 120, 140), (120, 70, 110), (240, 150, 130)),
    ((90, 150, 230), (190, 225, 250), (255, 250, 220), (110, 160, 120), (60, 120, 80), None),
    ((40, 50, 110), (240, 120, 90), (255, 210, 140), (80, 60, 110), (40, 30, 70), (200, 110, 100)),
    ((120, 190, 240), (225, 240, 250), (255, 255, 235), (150, 175, 200), (90, 120, 150), (100, 160, 200)),
    ((250, 200, 150), (255, 240, 205), (255, 250, 230), (160, 170, 110), (100, 120, 60), None),
    ((70, 120, 200), (170, 210, 240), (255, 250, 225), (70, 110, 130), (30, 70, 90), (60, 130, 170)),
]

NAMES = [
    ("Beach at dawn.jpg", 0, ["Holiday 2026"]),
    ("Harbour.jpg", 0, ["Holiday 2026"]),
    ("Evening walk.jpg", 0, ["Holiday 2026"]),
    ("Lighthouse.jpg", 1, ["Holiday 2026"]),
    ("Dunes.jpg", 1, ["Holiday 2026"]),
    ("Sunset over the bay.jpg", 1, ["Holiday 2026"]),
    ("Picnic spot.jpg", 1, []),
    ("Garden in May.jpg", 3, ["Garden"]),
    ("Apple tree.jpg", 3, ["Garden"]),
    ("Hills.jpg", 3, []),
    ("Lake.jpg", 6, []),
    ("Morning fog.jpg", 6, []),
]


def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def hills(draw, rnd, base, height, colour):
    points, x = [(0, H)], 0
    y = base
    while x <= W:
        y = max(base - height, min(base + height // 3, y + rnd.randint(-height // 4, height // 4)))
        points.append((x, y))
        x += rnd.randint(60, 140)
    points += [(W, y), (W, H)]
    draw.polygon(points, fill=colour)


def picture(seed):
    rnd = random.Random(seed)
    sky_top, sky_bottom, sun, far, near, water = PALETTES[seed % len(PALETTES)]
    img = Image.new("RGB", (W, H))
    draw = ImageDraw.Draw(img)
    horizon = int(H * rnd.uniform(0.55, 0.68))
    for y in range(H):
        draw.line([(0, y), (W, y)], fill=lerp(sky_top, sky_bottom, min(1, y / horizon)))
    r = rnd.randint(50, 90)
    sx, sy = rnd.randint(200, W - 200), rnd.randint(int(horizon * 0.35), int(horizon * 0.8))
    draw.ellipse([sx - r, sy - r, sx + r, sy + r], fill=sun)
    hills(draw, rnd, horizon - 40, 90, far)
    if water:
        for y in range(horizon + 30, H):
            draw.line([(0, y), (W, y)], fill=lerp(water, lerp(water, (30, 40, 70), 0.5), (y - horizon) / (H - horizon)))
        hills(draw, rnd, horizon + 60, 40, near)
        img.paste(Image.new("RGB", (W, H - horizon - 140), lerp(water, (40, 50, 90), 0.3)), (0, horizon + 140))
    else:
        hills(draw, rnd, horizon + 80, 120, near)
    return img.filter(ImageFilter.GaussianBlur(1.2))


def main():
    folder = os.path.join(REMOTE, "photos")
    os.makedirs(folder, exist_ok=True)
    today = datetime.now(timezone.utc).replace(hour=0, minute=0, second=0, microsecond=0)
    out = []
    for i, (name, days_ago, albums) in enumerate(NAMES):
        file = f"p{i:02}.jpg"
        picture(i).save(os.path.join(folder, file), quality=86)
        taken = today - timedelta(days=days_ago) + timedelta(hours=9 + i % 8, minutes=7 * i % 60)
        out.append({"uid": f"photo-{i:02}", "file": file, "name": name, "taken": taken.strftime("%Y-%m-%dT%H:%M:%S.000Z"), "albums": albums})
    with open(os.path.join(REMOTE, "photos.json"), "w") as f:
        json.dump({"photos": out, "albums": ["Holiday 2026", "Garden"]}, f)
    sharing = {
        "/my-files/Pictures/Holiday 2026": {
            "members": [
                {"uid": "m1", "inviteeEmail": "alex@example.com", "role": "editor"},
                {"uid": "m2", "inviteeEmail": "sam@example.com", "role": "viewer"},
            ],
            "protonInvitations": [],
            "nonProtonInvitations": [{"uid": "i1", "inviteeEmail": "robin@example.com", "role": "viewer"}],
            "urlAccess": {"uid": "u1", "url": "https://drive.proton.me/urls/DEMO0LINK0#example", "role": "viewer", "creationTime": "2026-12-01T10:00:00.000Z"},
        }
    }
    with open(os.path.join(REMOTE, "sharing.json"), "w") as f:
        json.dump(sharing, f)
    print("made", len(out), "demo photos", file=sys.stderr)


main()
