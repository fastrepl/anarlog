import argparse
import hashlib
import json
import re
from html import escape
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

from notebook_arcs import NotebookArcs


def card(frame, source, spec):
    with Image.open(source) as raw:
        x, y, w, h = spec["crop"]
        if min(x, y) < 0 or x + w > raw.width or y + h > raw.height:
            raise ValueError(f"{source}: crop outside capture")
        width = spec["width"]
        tile = raw.crop((x, y, x + w, y + h)).convert("RGB")
        tile = tile.resize((width, round(h * width / w)), Image.Resampling.LANCZOS)
    radius = spec.get("radius", 16)
    mask = Image.new("L", (tile.width * 3, tile.height * 3))
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, mask.width - 1, mask.height - 1), radius * 3, 255
    )
    mask = mask.resize(tile.size, Image.Resampling.LANCZOS)
    left = spec.get("left", (frame.width - width) // 2)
    top = spec.get("top", (frame.height - tile.height) // 2)
    shadow = Image.new("L", frame.size)
    shadow.paste(mask, (left, top + 10))
    layer = Image.new("RGBA", frame.size)
    layer.putalpha(
        shadow.filter(ImageFilter.GaussianBlur(15)).point(lambda v: v * 0.08)
    )
    frame.alpha_composite(layer)
    edge = Image.new("RGBA", (width + 2, tile.height + 2))
    ImageDraw.Draw(edge).rounded_rectangle(
        (0, 0, width + 1, tile.height + 1), radius + 1, fill=(51, 45, 35, 38)
    )
    frame.alpha_composite(edge, (left - 1, top - 1))
    tile.putalpha(mask)
    frame.alpha_composite(tile, (left, top))


def pointer():
    image = Image.new("RGBA", (120, 156))
    shape = [(10, 8), (10, 123), (39, 95), (60, 143), (82, 133), (61, 86), (102, 86)]
    draw = ImageDraw.Draw(image)
    draw.polygon(shape, "#19191c")
    draw.line(shape + shape[:1], "white", width=7, joint="curve")
    return image.resize((40, 52), Image.Resampling.LANCZOS)


def composite(grid, layer, phase=0):
    image = grid.frame(phase)
    image.paste(layer, (0, 0), layer)
    return image


def animate(path, grid, images, beats):
    cursor = pointer()
    frames, durations = [], []
    cover = composite(grid, images[beats[0][0]])
    palette = cover.quantize(231)
    accents = cover.quantize(24, method=Image.Quantize.MAXCOVERAGE)
    palette.putpalette(palette.getpalette() + accents.getpalette())
    total = sum(beat[1] for beat in beats)
    elapsed = 0
    for index, (source, duration, *actions) in enumerate(beats):
        click = None
        if actions:
            if (
                len(actions) != 1
                or not isinstance(actions[0], dict)
                or set(actions[0]) != {"click"}
            ):
                raise ValueError(
                    f"{source}: only an explicit click target can show the cursor"
                )
            if (
                duration < 300
                or index == len(beats) - 1
                or beats[index + 1][0] == source
            ):
                raise ValueError(
                    f"{source}: a click needs a lead-in and a captured result"
                )
            click = tuple(actions[0]["click"])
        steps = max(1, round(duration / 50))
        for step in range(steps):
            start = 10 * round(step * duration / (10 * steps))
            end = 10 * round((step + 1) * duration / (10 * steps))
            phase = 1 if elapsed + end == total else (elapsed + start) / total
            frame = composite(grid, images[source], phase)
            if click and start >= duration - 200:
                frame.paste(cursor, click, cursor)
            frames.append(frame.quantize(palette=palette, dither=Image.Dither.NONE))
            durations.append(end - start)
        elapsed += duration
    frames[0].save(
        path,
        save_all=True,
        append_images=frames[1:],
        duration=durations,
        loop=0,
        disposal=1,
    )


def compose(grid, raw, spec, key):
    frame = Image.new("RGBA", grid.size)
    for source, placement in spec.get("panels", {}).get(key, [(key, {})]):
        card(frame, raw / f"{source}.png", spec | placement)
    return frame


def render(recipe, raw, out, changelog=None):
    out.mkdir(parents=True, exist_ok=True)
    if changelog:
        if not re.fullmatch(r"\d+\.\d+\.\d+\.md", changelog.name):
            raise ValueError("Expected a stable desktop changelog file")
        notes = changelog.read_text()
        (out / "social").mkdir(exist_ok=True)
        (out / "heroes").mkdir(exist_ok=True)
    snippets, previews = [], []
    for name, spec in json.loads(recipe.read_text()).items():
        if changelog and notes.count(spec["anchor"]) != 1:
            raise ValueError(f"{name}: expected one matching passage in {changelog}")
        seed = changelog.stem if changelog else "newsletter"
        grid = NotebookArcs(spec["height"], seed)
        still = spec["still"]
        beats = spec.get("beats", [])
        if beats and beats[0][0] != still:
            raise ValueError(f"{name}: start the GIF on the still")
        if beats and beats[-1][0] != still:
            raise ValueError(f"{name}: end on the first state with the cursor hidden")
        images = {
            key: compose(grid, raw, spec, key)
            for key in dict.fromkeys([still] + [b[0] for b in beats])
        }
        cover = composite(grid, images[still])
        png = out / f"{name}.png"
        files = []
        if not changelog or not beats:
            cover.save(png, optimize=True)
            files.append(png)
        if beats:
            gif = out / f"{name}.gif"
            animate(gif, grid, images, beats)
            files.append(gif)
        alt = spec["alt"].translate(str.maketrans("‘’“”", "''\"\""))
        if changelog:
            hero = files.pop()
            digest = hashlib.sha256(hero.read_bytes()).hexdigest()[:12]
            hero = hero.replace(out / "heroes" / f"{name}-{digest}{hero.suffix}")
            url = f"https://static.anarlog.so/changelog/desktop/{changelog.stem}/{hero.name}"
            snippets.append(f'## {spec["heading"]}\n\n![{alt}]({url})')
            social = out / "social" / png.name
            social_grid = NotebookArcs(675, seed)
            social_card = compose(
                social_grid, raw, spec | spec.get("social", {}), still
            )
            composite(social_grid, social_card).save(social, optimize=True)
            files.extend([hero, social])
        else:
            alt = escape(alt, quote=False).replace('"', "&quot;")
            snippets.append(
                f'### {spec["heading"]}\n\n```xml\n<Image src="LOOPS_URL_FOR_{files[-1].name}" alt="{alt}" width="600" borderRadius="12" />\n```'
            )
        for path in files:
            size = path.stat().st_size
            with Image.open(path) as im:
                print(path.relative_to(out), im.size, size)
            if size >= 4_000_000:
                raise ValueError(f"{path}: over release visual size limit")
        previews.append(
            cover.resize((600, cover.height // 2), Image.Resampling.LANCZOS)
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
    parser = argparse.ArgumentParser()
    parser.add_argument("recipe", type=Path)
    parser.add_argument("raw", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--changelog", type=Path)
    render(**vars(parser.parse_args()))
