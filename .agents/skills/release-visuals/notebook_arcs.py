import math
import random
from functools import lru_cache

import numpy as np
from PIL import Image, ImageDraw

PAGE = "#f2f1ef"
WASH = "#fbf3d9"
STROKE = "#8a7d69"
BORDER = "#b7b6b5"
CELL = 80
INSET = 40
COLS = (1200 - 2 * INSET) // CELL


@lru_cache(maxsize=1)
def pattern():
    y, x = np.indices((CELL * 4, CELL * 4))
    distance = np.hypot(x + 0.5, CELL * 4 - y - 0.5) * 56 / (CELL * 4)
    strokes = np.logical_or.reduce(
        [np.abs(distance - r) <= 1 for r in (39, 32, 25, 17)]
    )
    return Image.fromarray(strokes.astype("uint8") * 128)


@lru_cache(maxsize=360)
def tile(angle):
    mask = pattern().rotate(-angle).resize((CELL, CELL), Image.Resampling.LANCZOS)
    cell = Image.new("RGB", (CELL, CELL), WASH)
    cell.paste(STROKE, (0, 0, CELL, CELL), mask)
    return cell


def turn(phase, index):
    quarter, progress = divmod(phase * 4, 1)
    t = min(1, max(0, (progress - index * 0.1) / 0.46))
    return round(90 * (quarter + t * t * (3 - 2 * t))) % 360


class NotebookArcs:
    def __init__(self, height, seed):
        rng = random.Random(seed)
        self.size = (1200, height)
        self.grid = Image.new("RGB", self.size, PAGE)
        rows = math.ceil((height - 2 * INSET) / CELL)
        last = rows - 1
        self.moving = []
        positions = [
            (2, 0),
            (COLS - 1, last // 2),
            (5, last),
            (10, 0),
            (0, last // 2),
            (12, last),
        ]
        for row in range(rows):
            for col in range(COLS):
                angle = rng.choice((0, 90, 180, 270))
                origin = (INSET + col * CELL, INSET + row * CELL)
                self.paint(self.grid, origin, angle)
                if (col, row) in positions:
                    self.moving.append((origin, angle, positions.index((col, row))))
        ImageDraw.Draw(self.grid).rectangle(
            (INSET - 2, INSET - 2, 1200 - INSET + 1, height - INSET + 1),
            outline=BORDER,
            width=2,
        )

    def paint(self, image, origin, angle):
        height = min(CELL, self.size[1] - INSET - origin[1])
        image.paste(tile(angle).crop((0, 0, CELL, height)), origin)

    def frame(self, phase=0):
        image = self.grid.copy()
        for origin, angle, index in self.moving:
            self.paint(image, origin, (angle + turn(phase, index)) % 360)
        lines = ImageDraw.Draw(image)
        right, bottom = self.size[0] - INSET, self.size[1] - INSET
        for x in range(INSET + CELL, right, CELL):
            lines.rectangle((x - 1, INSET, x, bottom - 1), fill=BORDER)
        for y in range(INSET + CELL, bottom, CELL):
            lines.rectangle((INSET, y - 1, right - 1, y), fill=BORDER)
        return image
