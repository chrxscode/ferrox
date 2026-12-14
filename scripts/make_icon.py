"""Erzeugt das Ferrox-Icon (assets/ferrox.ico + assets/ferrox.png).

Motiv: dunkle, abgerundete Kachel, darauf ein Ordner in Rost-Orange mit
einem hellen Blitz (= schnell). Gezeichnet in 1024 px und herunterskaliert,
damit die Kanten auch bei 16 px sauber sind.

Aufruf:  python scripts/make_icon.py
"""

from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

S = 1024
ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "assets"


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def vertical_gradient(size, top, bottom):
    w, h = size
    g = Image.new("RGBA", size)
    d = ImageDraw.Draw(g)
    for y in range(h):
        d.line([(0, y), (w, y)], fill=lerp(top, bottom, y / max(1, h - 1)) + (255,))
    return g


def mask_rounded(size, box, radius):
    m = Image.new("L", size, 0)
    ImageDraw.Draw(m).rounded_rectangle(box, radius=radius, fill=255)
    return m


def build(simple=False):
    """simple=True: weniger Details für 16–32 px."""
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))

    # --- Kachel ---------------------------------------------------------
    pad = 40 if not simple else 0
    tile_box = (pad, pad, S - pad, S - pad)
    tile_mask = mask_rounded((S, S), tile_box, 210 if not simple else 180)
    tile = vertical_gradient((S, S), (0x2D, 0x30, 0x38), (0x16, 0x17, 0x1B))
    img.paste(tile, (0, 0), tile_mask)
    if not simple:
        # feiner heller Rand oben
        rim = Image.new("L", (S, S), 0)
        ImageDraw.Draw(rim).rounded_rectangle(tile_box, radius=210, outline=255, width=10)
        rim = ImageChops.multiply(rim, vertical_gradient((S, S), (90, 90, 90), (0, 0, 0)).convert("L"))
        img.paste((255, 255, 255, 255), (0, 0), rim.point(lambda v: v // 3))

    # --- Ordner ---------------------------------------------------------
    fx0, fx1 = 170, 854
    back_top, front_top, fy1 = 270, 380, 800
    if simple:
        fx0, fx1, back_top, front_top, fy1 = 110, 914, 220, 340, 840

    # Schatten
    if not simple:
        sh = Image.new("L", (S, S), 0)
        ImageDraw.Draw(sh).rounded_rectangle((fx0 + 10, front_top + 40, fx1 + 10, fy1 + 40), radius=70, fill=170)
        sh = sh.filter(ImageFilter.GaussianBlur(38))
        img.paste((0, 0, 0, 255), (0, 0), ImageChops.multiply(sh, tile_mask))

    # Rückseite mit Reiter
    back = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(back)
    d.rounded_rectangle((fx0, back_top + 60, fx1, fy1), radius=60, fill=255)
    tab_w = (fx1 - fx0) * 0.42
    d.rounded_rectangle((fx0, back_top, fx0 + tab_w, back_top + 140), radius=50, fill=255)
    d.polygon([(fx0 + tab_w - 40, back_top), (fx0 + tab_w + 70, back_top + 90), (fx0 + tab_w - 40, back_top + 90)], fill=255)
    img.paste(vertical_gradient((S, S), (0xB8, 0x4A, 0x14), (0x8A, 0x32, 0x0C)), (0, 0), back)

    # Vorderseite
    front = mask_rounded((S, S), (fx0, front_top, fx1, fy1), 60)
    img.paste(vertical_gradient((S, S), (0xF5, 0x8A, 0x45), (0xD4, 0x5A, 0x1A)), (0, 0), front)
    if not simple:
        # Glanzkante oben an der Vorderseite
        gl = Image.new("L", (S, S), 0)
        ImageDraw.Draw(gl).rounded_rectangle((fx0, front_top, fx1, front_top + 26), radius=13, fill=110)
        img.paste((255, 220, 190, 255), (0, 0), ImageChops.multiply(gl, front))

    # --- Blitz ----------------------------------------------------------
    cx, cy = (fx0 + fx1) / 2 + 10, (front_top + fy1) / 2 + 10
    k = 1.0 if not simple else 1.15
    bolt = [
        (60, -250), (-150, 40), (-15, 40), (-70, 250), (150, -60), (10, -60), (75, -250),
    ]
    pts = [(cx + x * k, cy + y * k) for x, y in bolt]
    if not simple:
        bs = Image.new("L", (S, S), 0)
        ImageDraw.Draw(bs).polygon([(x + 12, y + 16) for x, y in pts], fill=150)
        bs = bs.filter(ImageFilter.GaussianBlur(14))
        img.paste((0x5A, 0x1E, 0x05, 255), (0, 0), ImageChops.multiply(bs, front))
    bm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(bm).polygon(pts, fill=255)
    img.paste(vertical_gradient((S, S), (0xFF, 0xFB, 0xF0), (0xFF, 0xE2, 0xB8)), (0, 0), bm)

    return img


def main():
    OUT.mkdir(exist_ok=True)
    big = build()
    small = build(simple=True)
    frames = {}
    for size in (256, 128, 64, 48, 40, 32, 24, 20, 16):
        src = big if size >= 48 else small
        frames[size] = src.resize((size, size), Image.LANCZOS)
    frames[256].save(OUT / "ferrox.png")
    big.resize((512, 512), Image.LANCZOS).save(OUT / "ferrox-512.png")
    frames[256].save(OUT / "ferrox.ico", sizes=[(s, s) for s in frames], append_images=[frames[s] for s in frames if s != 256])
    print("ok:", OUT)


if __name__ == "__main__":
    main()
