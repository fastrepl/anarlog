import argparse
import re
import shutil
from pathlib import Path

from playwright.sync_api import sync_playwright


def preview(notes, heroes, out):
    prefix = f"https://static.anarlog.so/changelog/desktop/{notes.stem}/"
    images = {
        prefix + image.name: image
        for image in heroes.iterdir()
        if image.suffix in (".png", ".gif")
    }
    expected = re.findall(r"!\[([^\]]*)\]\(([^)]+)\)", notes.read_text())
    if not images or images.keys() != {url for _, url in expected}:
        raise ValueError("Use the hero files referenced in this release's Markdown")
    if any(not alt.strip() for alt, _ in expected):
        raise ValueError("Describe every release visual in its alt text")
    out.mkdir(parents=True, exist_ok=True)
    with sync_playwright() as engine:
        browser = engine.chromium.launch(executable_path=shutil.which("chromium"))
        page = browser.new_page()
        page.route(
            prefix + "*",
            lambda route: route.fulfill(path=images[route.request.url]),
        )
        for width in [1440, 390]:
            page.set_viewport_size({"width": width, "height": 920})
            page.goto(f"http://127.0.0.1:3000/changelog/desktop/{notes.stem}/")
            page.locator("article img").first.wait_for()
            actual = page.locator("article img").evaluate_all(
                """async elements => {
                    await document.fonts.ready;
                    await Promise.all(elements.map(image => image.decode()));
                    return elements.map(image => [image.alt, image.src, image.naturalWidth]);
                }"""
            )
            if actual != [[alt, url, 1200] for alt, url in expected]:
                raise ValueError(f"Check rendered images: {actual}")
            page.screenshot(path=out / f"{notes.stem}-{width}.png", full_page=True)
        browser.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("notes", type=Path)
    parser.add_argument("heroes", type=Path)
    parser.add_argument("out", type=Path)
    preview(**vars(parser.parse_args()))
