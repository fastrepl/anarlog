import json
import sys
from html import escape
from pathlib import Path

import numpy as np
from PIL import Image, ImageColor, ImageDraw, ImageFilter


def backdrop(height, colors):
    sky, light, dusk = [np.array(ImageColor.getrgb(c)) for c in colors]
    y, x = np.mgrid[0 : 1 : complex(height), 0:1:1200j]
    curve = y + 0.33 * np.sin(x * 4 - 0.8)
    glow = np.exp(-((curve - 0.14) ** 2) / 0.13)
    shade = np.exp(-((curve - 1.08) ** 2) / 0.17 - (x - 0.2) ** 2)
    rgb = sky + glow[..., None] * (light - sky) + shade[..., None] * (dusk - sky)
    return Image.fromarray(np.clip(rgb, 0, 255).astype("uint8"))


def card(background, source, spec):
    with Image.open(source) as raw:
        x, y, w, h = spec["crop"]
        if min(x, y) < 0 or x + w > raw.width or y + h > raw.height:
            raise ValueError(f"{source}: crop outside capture")
        width = spec["width"]
        tile = raw.crop((x, y, x + w, y + h)).convert("RGB")
        tile = tile.resize((width, round(h * width / w)), Image.Resampling.LANCZOS)
    radius = spec.get("radius", 28)
    mask = Image.new("L", (tile.width * 3, tile.height * 3))
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, mask.width - 1, mask.height - 1), radius * 3, 255
    )
    mask = mask.resize(tile.size, Image.Resampling.LANCZOS)
    frame = background.copy()
    left = spec.get("left", (frame.width - width) // 2)
    top = spec.get("top", (frame.height - tile.height) // 2)
    for offset, blur, opacity in [(24, 30, 0.22), (4, 6, 0.12)]:
        shadow = Image.new("L", frame.size)
        shadow.paste(mask, (left, top + offset))
        frame.paste(
            "#28213c",
            (0, 0, *frame.size),
            shadow.filter(ImageFilter.GaussianBlur(blur)).point(lambda v: v * opacity),
        )
    frame.paste(tile, (left, top), mask)
    return frame


def pointer():
    image = Image.new("RGBA", (120, 156))
    shape = [(10, 8), (10, 123), (39, 95), (60, 143), (82, 133), (61, 86), (102, 86)]
    draw = ImageDraw.Draw(image)
    draw.polygon(shape, "#19191c")
    draw.line(shape + shape[:1], "white", width=7, joint="curve")
    return image.resize((40, 52), Image.Resampling.LANCZOS)


def animate(path, images, beats):
    cursor = pointer()
    frames, durations = [], []
    cover = images[beats[0][0]]
    palette = cover.quantize(231)
    accents = cover.quantize(24, method=Image.Quantize.MAXCOVERAGE)
    palette.putpalette(palette.getpalette() + accents.getpalette())
    for index, (source, hold, x, y) in enumerate(beats):
        target, _, nx, ny = beats[(index + 1) % len(beats)]
        fade = source is None or target is None
        steps = 5 if fade else (1 if (x, y) == (nx, ny) else 10)
        for step in range(steps):
            t = step / steps
            t = t * t * (3 - 2 * t)
            frame = (
                Image.blend(images[source], images[target], t)
                if fade
                else images[source].copy()
            )
            pos = (round(x + t * (nx - x)), round(y + t * (ny - y)))
            frame.paste(cursor, pos, cursor)
            frames.append(frame.quantize(palette=palette, dither=Image.Dither.NONE))
            durations.append(hold if not step else 40)
    frames[0].save(
        path,
        save_all=True,
        append_images=frames[1:],
        duration=durations,
        loop=0,
        disposal=1,
    )


def render(recipe, raw, out):
    out.mkdir(parents=True, exist_ok=True)
    snippets, previews = [], []
    for name, spec in json.loads(recipe.read_text()).items():
        background = backdrop(spec["height"], spec["colors"])
        still = spec["still"]
        beats = spec.get("beats", [])
        if beats and beats[0][0] != still:
            raise ValueError(f"{name}: start the GIF on the still")
        images = {None: background}
        for key in dict.fromkeys([still] + [b[0] for b in beats]):
            if key is None:
                continue
            frame = background
            for source, placement in spec.get("panels", {}).get(key, [(key, {})]):
                frame = card(frame, raw / f"{source}.png", spec | placement)
            images[key] = frame
        png = out / f"{name}.png"
        images[still].save(png, optimize=True)
        files = [png]
        if beats:
            gif = out / f"{name}.gif"
            animate(gif, images, beats)
            files.append(gif)
        for path in files:
            size = path.stat().st_size
            print(path.name, background.size, size)
            if size > 4_000_000:
                raise ValueError(f"{path}: over Loops upload limit")
        alt = spec["alt"].translate(str.maketrans("‘’“”", "''\"\""))
        alt = escape(alt, quote=False).replace('"', "&quot;")
        snippets.append(
            f'### {spec["heading"]}\n\n```xml\n<Image src="LOOPS_URL_FOR_{files[-1].name}" alt="{alt}" width="600" borderRadius="12" />\n```'
        )
        previews.append(
            images[still].resize(
                (600, background.height // 2), Image.Resampling.LANCZOS
            )
        )
    (out / "sections.md").write_text("\n\n".join(snippets) + "\n")
    sheet = Image.new(
        "RGB",
        (600, sum(im.height for im in previews) + 16 * (len(previews) - 1)),
        "white",
    )
    y = 0
    for preview in previews:
        sheet.paste(preview, (0, y))
        y += preview.height + 16
    sheet.save(out / "preview.png")


if __name__ == "__main__":
    render(*(Path(arg) for arg in sys.argv[1:]))
