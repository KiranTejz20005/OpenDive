"""Draws the OpenDive icon: a parachute canopy carrying a pointer arrow
down through a sky tile. Writes icon.png (1024), icon.ico (16 to 256) and
favicon PNGs. Run: python3 assets/make_icon.py (needs Pillow)."""
import math, pathlib
from PIL import Image, ImageDraw

S = 1024
HERE = pathlib.Path(__file__).parent

def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))

def draw(size_hint):
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    # Sky tile: rounded square, dusk blue at the top to sky blue at the bottom.
    grad = Image.new("RGBA", (S, S))
    gd = ImageDraw.Draw(grad)
    top, bottom = (24, 44, 110), (64, 160, 240)
    for y in range(S):
        gd.line([(0, y), (S, y)], fill=lerp(top, bottom, y / S) + (255,))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle([16, 16, S - 16, S - 16], radius=230, fill=255)
    img.paste(grad, (0, 0), mask)
    d = ImageDraw.Draw(img)
    small = size_hint <= 32
    white = (255, 255, 255, 255)
    # Canopy: the top half of an ellipse with a scalloped hem.
    cx, cy, rx, ry = S // 2, 430, 330, 250
    pts = [(cx + rx * math.cos(math.pi + math.pi * i / 64), cy + ry * math.sin(math.pi + math.pi * i / 64)) for i in range(65)]
    cells = 4
    hem = []
    for k in range(cells):
        x0 = cx + rx - (2 * rx) * k / cells
        x1 = cx + rx - (2 * rx) * (k + 1) / cells
        for i in range(1, 17):
            t = i / 16
            x = x0 + (x1 - x0) * t
            hem.append((x, cy - 46 * math.sin(math.pi * t)))
    d.polygon(pts + hem, fill=white)
    if not small:
        # Panel seams.
        seam = (190, 214, 245, 255)
        for k in range(1, cells):
            x = cx - rx + (2 * rx) * k / cells
            d.line([(x, cy - 40), (cx + (x - cx) * 0.55, cy - ry + 30)], fill=seam, width=14)
    # Lines from the hem down to the pointer.
    tip = (cx - 30, 690)
    lw = 10 if not small else 26
    for k in range(cells + 1):
        x = cx - rx + (2 * rx) * k / cells
        d.line([(x, cy), (tip[0] + 40, tip[1] + 20)], fill=(235, 242, 255, 255), width=lw)
    # The pointer arrow, the one doing the skydive.
    ax, ay, a = tip[0], tip[1], 1.0 if not small else 1.35
    arrow = [(0, 0), (0, 250), (62, 194), (108, 290), (150, 270), (106, 178), (186, 178)]
    arrow = [(ax + x * a, ay + y * a - (40 if small else 0)) for x, y in arrow]
    d.polygon(arrow, fill=(255, 148, 54, 255), outline=white, width=18 if not small else 30)
    return img

big = draw(1024)
big.save(HERE / "icon.png")
sizes = [16, 24, 32, 48, 64, 128, 256]
frames = [(draw(s) if s <= 32 else big).resize((s, s), Image.LANCZOS) for s in sizes]
frames[-1].save(HERE / "icon.ico", sizes=[(s, s) for s in sizes], append_images=frames[:-1])
for s in (32, 180, 512):
    big.resize((s, s), Image.LANCZOS).save(HERE / f"icon-{s}.png")
print("ok")
