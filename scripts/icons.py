"""Draws the app icons into assets/icons. Needs Pillow; run it again after a change here.

usage: python scripts/icons.py
"""
import math
import pathlib

from PIL import Image, ImageDraw

RED, WHITE, DARK, STEEL = "#EF4444", "#FFFFFF", "#16181B", "#414750"
SIZES = [256, 64, 48, 40, 32, 24, 20, 16]
FINE = 8  # Drawn this much larger, then scaled down, for smooth edges.


def tile(size, fill, edge=None):
    n = size * FINE
    image = Image.new("RGBA", (n, n))
    draw = ImageDraw.Draw(image)
    draw.rounded_rectangle((0, 0, n - 1, n - 1), n * 0.2, fill=edge or fill)
    if edge:
        rim = max(FINE, n * 0.025)
        draw.rounded_rectangle((rim, rim, n - 1 - rim, n - 1 - rim), n * 0.2 - rim, fill=fill)
    return image, draw, n


def upscaler(size):
    """An arrow up, off a base line."""
    image, draw, n = tile(size, RED)
    at = lambda *points: [(x * n, y * n) for x, y in points]
    draw.polygon(at((0.5, 0.16), (0.8, 0.48), (0.61, 0.48), (0.61, 0.68), (0.39, 0.68), (0.39, 0.48), (0.2, 0.48)), fill=WHITE)
    draw.rectangle(at((0.24, 0.76), (0.76, 0.84)), fill=WHITE)
    return image.resize((size, size), Image.LANCZOS)


def cubiculum(size):
    """A small room: a cube seen from a corner, its lid lit."""
    image, draw, n = tile(size, DARK, STEEL)
    r = 0.34 * n
    corner = [(n / 2 + r * math.sin(math.radians(a)), n / 2 - r * math.cos(math.radians(a))) for a in range(0, 360, 60)]
    middle = (n / 2, n / 2)
    draw.polygon([corner[0], corner[1], middle, corner[5]], fill=RED)
    line = round(n * (0.055 if size >= 40 else 0.085))
    for a, b in [(corner[i], corner[(i + 1) % 6]) for i in range(6)] + [(middle, corner[i]) for i in (1, 3, 5)]:
        draw.line([a, b], fill=WHITE, width=line)
        for x, y in (a, b):
            draw.ellipse((x - line / 2, y - line / 2, x + line / 2, y + line / 2), fill=WHITE)
    return image.resize((size, size), Image.LANCZOS)


def archivum(size):
    """A drawer of index cards, one pulled up."""
    image, draw, n = tile(size, DARK, STEEL)
    line = round(n * (0.055 if size >= 40 else 0.085))
    at = lambda *v: tuple(x * n for x in v)
    draw.rectangle(at(0.34, 0.18, 0.66, 0.56), fill=RED)
    draw.rounded_rectangle(at(0.18, 0.46, 0.82, 0.8), n * 0.05, fill=DARK, outline=WHITE, width=line)
    draw.line(at(0.4, 0.63, 0.6, 0.63), fill=WHITE, width=line)
    return image.resize((size, size), Image.LANCZOS)


out = pathlib.Path(__file__).parent.parent / "assets" / "icons"
for draw_icon in (upscaler, cubiculum, archivum):
    images = [draw_icon(s) for s in SIZES]
    images[0].save(out / f"{draw_icon.__name__}.png", optimize=True)
    images[0].save(out / f"{draw_icon.__name__}.ico", sizes=[(s, s) for s in SIZES], append_images=images[1:])
