import { useRef, useState } from "react";

import { cn } from "@anlg/utils";

import { useMotionInView } from "@/hooks/use-motion-in-view";
import { useMountEffect } from "@/hooks/useMountEffect";

const TARGET_CELL_SIZE = 40;
const ROTATIONS = [0, 90, 180, 270] as const;

function CellPattern() {
  return (
    <svg viewBox="0 0 56 56" className="size-full" aria-hidden="true">
      {[39, 32, 25, 17].map((r) => (
        <circle
          key={r}
          cx={0}
          cy={56}
          r={r}
          fill="none"
          stroke="var(--color-border-bright)"
          opacity={0.5}
          strokeWidth={2}
        />
      ))}
    </svg>
  );
}

export function NotebookGrid({ className }: { className?: string }) {
  const containerRef = useRef<HTMLDivElement>(null);
  const playing = useMotionInView(containerRef);
  const [grid, setGrid] = useState({ cols: 0, cellSize: TARGET_CELL_SIZE });
  const [rotations, setRotations] = useState<number[]>([]);
  const currentCell = useRef(-1);

  useMountEffect(() => {
    const element = containerRef.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => {
      const { width, height } = entry.contentRect;
      const cols = Math.max(1, Math.round(width / TARGET_CELL_SIZE));
      const cellSize = width / cols;
      const rows = cellSize > 0 ? Math.ceil(height / cellSize) : 0;
      setGrid({ cols, cellSize });
      setRotations((previous) =>
        Array.from(
          { length: cols * rows },
          (_, i) =>
            previous[i] ??
            ROTATIONS[Math.floor(Math.random() * ROTATIONS.length)],
        ),
      );
      currentCell.current = -1;
    });
    observer.observe(element);
    return () => observer.disconnect();
  });

  const rotateCellUnderPointer = (event: React.PointerEvent) => {
    const element = containerRef.current;
    if (!element || grid.cols === 0) return;
    const rect = element.getBoundingClientRect();
    const x = Math.floor((event.clientX - rect.left) / grid.cellSize);
    const y = Math.floor((event.clientY - rect.top) / grid.cellSize);
    const index = y * grid.cols + x;
    if (x < 0 || x >= grid.cols || index < 0 || index >= rotations.length) {
      return;
    }
    if (index === currentCell.current) return;
    currentCell.current = index;
    setRotations((previous) => {
      const next = [...previous];
      next[index] = (next[index] ?? 0) + 90;
      return next;
    });
  };

  return (
    <div
      ref={containerRef}
      aria-hidden="true"
      className={cn([
        "border-color-brand grid overflow-hidden border",
        className,
      ])}
      style={{ gridTemplateColumns: `repeat(${grid.cols || 1}, 1fr)` }}
      onPointerMove={playing ? rotateCellUnderPointer : undefined}
      onPointerLeave={() => {
        currentCell.current = -1;
      }}
    >
      {rotations.map((rotation, index) => (
        <div
          key={index}
          className="relative aspect-square overflow-hidden"
          style={{ boxShadow: "0px 0px 0px 0.5px var(--color-border)" }}
        >
          <div
            className={cn([
              "duration-base absolute inset-0 transition-[rotate]",
              index % 3 === 0 && "motion-safe:animate-notebook-turn",
            ])}
            style={{
              rotate: `${rotation}deg`,
              animationDelay: `${-index * 1.27}s`,
              animationPlayState: playing ? "running" : "paused",
            }}
          >
            <CellPattern />
          </div>
        </div>
      ))}
    </div>
  );
}
