"""Draws the app icon: an SD card with gold contacts and a green "verified" badge.

Writes res/app.ico (16-256 px, each size rendered separately so small sizes stay
crisp) and res/icon128.rgba (raw RGBA for the window icon). Requires Pillow.
Run:  python res/make_icon.py
"""
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

HERE = Path(__file__).parent
SS = 4  # supersampling factor


def card_polygon(x0, y0, x1, y1, notch, r):
    """Rounded card outline with the SD cut corner at the top right."""
    pts = []
    import math

    def arc(cx, cy, a0, a1, n=12):
        for i in range(n + 1):
            a = math.radians(a0 + (a1 - a0) * i / n)
            pts.append((cx + r * math.cos(a), cy + r * math.sin(a)))

    arc(x0 + r, y0 + r, 180, 270)            # top-left
    pts.append((x1 - notch, y0))              # along top to the notch
    pts.append((x1, y0 + notch))              # diagonal cut
    arc(x1 - r, y1 - r, 0, 90)                # bottom-right
    arc(x0 + r, y1 - r, 90, 180)              # bottom-left
    return pts


def vgrad(w, h, top, bottom):
    g = Image.new("RGBA", (w, h))
    px = g.load()
    for y in range(h):
        t = y / max(1, h - 1)
        c = tuple(int(top[i] + (bottom[i] - top[i]) * t) for i in range(4))
        for x in range(w):
            px[x, y] = c
    return g


def render(size):
    S = size * SS
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    small = size <= 24
    # card box
    m = S * (0.08 if small else 0.10)
    x0, y0 = S * (0.14 if small else 0.17), m
    x1, y1 = S - x0, S - m
    notch = (x1 - x0) * 0.30
    r = S * 0.06
    poly = card_polygon(x0, y0, x1, y1, notch, r)

    # soft shadow
    if not small:
        sh = Image.new("RGBA", (S, S), (0, 0, 0, 0))
        ImageDraw.Draw(sh).polygon([(x + S * 0.015, y + S * 0.025) for x, y in poly], fill=(0, 0, 0, 110))
        img.alpha_composite(sh.filter(ImageFilter.GaussianBlur(S * 0.025)))

    # card body with a blue gradient
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).polygon(poly, fill=255)
    body = vgrad(S, S, (64, 132, 222, 255), (24, 70, 150, 255))
    img.paste(body, (0, 0), mask)
    d = ImageDraw.Draw(img)
    d.line(poly + [poly[0]], fill=(14, 40, 92, 255), width=max(SS, int(S * 0.018)), joint="curve")

    # gold contacts along the top
    n = 3 if size <= 16 else 4 if small else 6
    cx0 = x0 + (x1 - x0) * 0.10
    cx1 = x1 - notch - (x1 - x0) * 0.02
    cw = (cx1 - cx0) / n
    ctop, cbot = y0 + (y1 - y0) * 0.07, y0 + (y1 - y0) * (0.30 if small else 0.26)
    for i in range(n):
        a = cx0 + i * cw + cw * 0.16
        b = cx0 + (i + 1) * cw - cw * 0.16
        d.rounded_rectangle([a, ctop, b, cbot], radius=cw * 0.18, fill=(240, 196, 70, 255), outline=(170, 120, 20, 255), width=max(1, SS // 2))

    # label area
    if not small:
        lx0, lx1 = x0 + (x1 - x0) * 0.10, x1 - (x1 - x0) * 0.10
        ly0, ly1 = y0 + (y1 - y0) * 0.38, y1 - (y1 - y0) * 0.08
        d.rounded_rectangle([lx0, ly0, lx1, ly1], radius=S * 0.035, fill=(235, 242, 252, 255))
        # two "text" lines
        for k, wfrac in enumerate((0.62, 0.42)):
            yy = ly0 + (ly1 - ly0) * (0.16 + 0.15 * k)
            d.rounded_rectangle([lx0 + (lx1 - lx0) * 0.10, yy, lx0 + (lx1 - lx0) * (0.10 + wfrac), yy + (ly1 - ly0) * 0.07],
                                radius=S * 0.01, fill=(150, 172, 205, 255))

    # green verified badge, bottom right
    br = S * (0.25 if small else 0.205)
    bx, by = S - br - S * (0.02 if small else 0.04), S - br - S * (0.02 if small else 0.035)
    d.ellipse([bx - br, by - br, bx + br, by + br], fill=(255, 255, 255, 255))
    rr = br * 0.86
    bm = Image.new("L", (S, S), 0)
    ImageDraw.Draw(bm).ellipse([bx - rr, by - rr, bx + rr, by + rr], fill=255)
    img.paste(vgrad(S, S, (70, 200, 100, 255), (24, 140, 60, 255)), (0, 0), bm)
    w = max(SS, int(br * (0.40 if size <= 16 else 0.30 if small else 0.24)))
    d.line([(bx - rr * 0.48, by + rr * 0.02), (bx - rr * 0.12, by + rr * 0.36), (bx + rr * 0.50, by - rr * 0.34)],
           fill=(255, 255, 255, 255), width=w, joint="curve")

    return img.resize((size, size), Image.LANCZOS)


def main():
    sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    imgs = {s: render(s) for s in sizes}
    imgs[256].save(HERE / "app.ico", sizes=[(s, s) for s in sizes], append_images=[imgs[s] for s in sizes if s != 256])
    imgs[128].save(HERE / "icon128.png")
    (HERE / "icon128.rgba").write_bytes(imgs[128].tobytes())
    # preview sheet for checking by eye
    sheet = Image.new("RGBA", (sum(sizes) + 10 * len(sizes) + 10, 276), (40, 40, 40, 255))
    x = 10
    for s in sizes:
        sheet.alpha_composite(imgs[s], (x, 10))
        x += s + 10
    sheet.save(HERE.parent / "target" / "icon_preview.png")


if __name__ == "__main__":
    main()
