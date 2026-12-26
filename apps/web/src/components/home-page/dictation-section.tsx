import "./dictation-section.css";

import { Link } from "@tanstack/react-router";
import { useId, useRef, useState } from "react";

import { buttonVariants } from "@anlg/ui/components/ui/button";
import { cn } from "@anlg/utils";

import { useMotionInView } from "@/hooks/use-motion-in-view";
import { useMountEffect } from "@/hooks/useMountEffect";

const rawSpeechParts = [
  { text: "um ", filler: true },
  { text: "thanks for making time today. ", filler: false },
  { text: "you know ", filler: true },
  {
    text: "the standup notes are in Anarlog, and the client liked the direction. ",
    filler: false,
  },
  { text: "like ", filler: true },
  {
    text: "we should make the next version easier to get started with. ",
    filler: false,
  },
  { text: "uh ", filler: true },
  {
    text: "let’s simplify the first screen and put the main action at the top. ",
    filler: false,
  },
  { text: "I mean ", filler: true },
  {
    text: "people should know what to do without reading a whole guide. ",
    filler: false,
  },
  { text: "so, um ", filler: true },
  { text: "I’ll send the updated proposal tomorrow morning. ", filler: false },
  { text: "you know ", filler: true },
  {
    text: "please add your feedback before Thursday so we can review it together. ",
    filler: false,
  },
  { text: "and, like ", filler: true },
  {
    text: "if anything is unclear, leave a comment next to the relevant section. ",
    filler: false,
  },
  { text: "um ", filler: true },
  {
    text: "after that, we can share the final plan with the team and get started. ",
    filler: false,
  },
];

const polishedSpeech =
  "Thanks for making time today. The standup notes are in Anarlog, and the client liked the direction. We should make the next version easier to get started with. Let’s simplify the first screen and put the main action at the top. People should know what to do without reading a whole guide. I’ll send the updated proposal tomorrow morning. Please add your feedback before Thursday so we can review it together. If anything is unclear, leave a comment next to the relevant section. After that, we can share the final plan with the team and get started. ";

const rawSpeech = rawSpeechParts.map((part) => part.text).join("");
const cycleMs = 75000;

export function DictationSection() {
  return (
    <section id="dictation" className="pt-16 md:pt-20">
      <h2 className="text-color text-2xl leading-tight tracking-wide md:text-4xl">
        <span className="opacity-45">Stop typing.</span> Start talking.
      </h2>
      <p className="text-color mx-auto mt-6 max-w-xl text-lg leading-8">
        Dictation, built right into Anarlog. Turn your thoughts into text in the
        apps you already use.
      </p>
      <SpeechFlowVisual />
    </section>
  );
}

function SpeechFlowVisual() {
  const id = useId();
  const stageRef = useRef<HTMLDivElement>(null);
  const playing = useMotionInView(stageRef);
  const svgRef = useRef<SVGSVGElement>(null);
  const [geometry, setGeometry] = useState({
    left: -80,
    right: 1180,
    compact: false,
  });

  useMountEffect(() => {
    const compactLayout = window.matchMedia("(max-width: 760px)");
    const measure = () => {
      if (stageRef.current && svgRef.current) {
        const scale = svgRef.current.clientWidth / 1180;
        const stage = stageRef.current.getBoundingClientRect();
        const center = stage.left + stage.width / 2;
        const viewport = document.documentElement.clientWidth;
        const left = Math.min(-80, 590 - center / scale - 32);
        const right = Math.max(1180, 590 + (viewport - center) / scale + 32);
        const compact = compactLayout.matches;
        setGeometry((previous) =>
          previous.left === left &&
          previous.right === right &&
          previous.compact === compact
            ? previous
            : { left, right, compact },
        );
      }
    };
    const observer = new ResizeObserver(measure);
    observer.observe(document.documentElement);
    if (svgRef.current) observer.observe(svgRef.current);
    if (stageRef.current) observer.observe(stageRef.current);
    return () => observer.disconnect();
  });

  const { left, right, compact } = geometry;
  const ribbonTail = right - 1180;

  return (
    <div
      ref={stageRef}
      className="speech-flow-stage"
      aria-label="Rough speech becomes polished text"
    >
      <p className="sr-only">
        Rough speech: {rawSpeech}. Polished text: {polishedSpeech}
      </p>
      <svg
        ref={svgRef}
        className="speech-flow-svg"
        viewBox="0 0 1180 360"
        preserveAspectRatio="xMidYMid meet"
        aria-hidden="true"
      >
        <path
          id={`${id}-raw`}
          d={`M${left} 226 H-80 C -10 226 20 184 90 184 C 160 184 170 266 240 250 C 310 234 330 156 400 166 C 442 172 466 176 500 176`}
        />
        <path
          id={`${id}-polished`}
          className="speech-flow-ribbon"
          d={`M650 176 C 730 176 750 204 820 196 C 890 188 910 132 980 124 C 1050 116 1110 144 1180 96 C ${1180 + ribbonTail / 3} ${96 - (ribbonTail * 48) / 210} ${1180 + (2 * ribbonTail) / 3} ${96 - ribbonTail / 2} ${right} ${96 - ribbonTail * 0.65}`}
        />
        <SpeechStream
          key={`raw-${left}-${playing}`}
          pathId={`${id}-raw`}
          raw
          playing={playing}
        />
        <SpeechStream
          key={`polished-${right}-${compact}-${playing}`}
          pathId={`${id}-polished`}
          playing={playing}
        />
      </svg>

      <Link
        className={buttonVariants({
          size: "hero",
          className: "speech-flow-control",
        })}
        to="/download/"
      >
        <span
          className="speech-flow-bars"
          data-playing={playing}
          aria-hidden="true"
        >
          <span />
          <span />
          <span />
        </span>
        <span className="speech-flow-control__label">
          Try dictation with Pro
        </span>
      </Link>
    </div>
  );
}

function pathTransforms(path: SVGPathElement, distance: number) {
  const steps = Math.ceil(distance / 12);
  return Array.from({ length: steps + 1 }, (_, i) => {
    const d = (distance * i) / steps;
    const point = path.getPointAtLength(d);
    const a = path.getPointAtLength(d - 1);
    const b = path.getPointAtLength(d + 1);
    const angle = Math.atan2(b.y - a.y, b.x - a.x);
    return `translate(${point.x}px, ${point.y}px) rotate(${angle}rad)`;
  });
}

function SpeechStream({
  pathId,
  raw = false,
  playing,
}: {
  pathId: string;
  raw?: boolean;
  playing: boolean;
}) {
  const source = useRef<SVGTextElement>(null);
  const stream = useRef<HTMLDivElement>(null);
  const parts = raw
    ? rawSpeechParts
    : [{ text: polishedSpeech, filler: false }];

  useMountEffect(() => {
    if (!playing) return;
    let cancelled = false;
    let timer: number;
    const start = () => {
      const text = source.current;
      const group = stream.current;
      const path = document.getElementById(pathId);
      if (cancelled || !text || !group || !(path instanceof SVGPathElement))
        return;

      const length = text.getComputedTextLength();
      const distance = path.getTotalLength();
      if (
        !distance ||
        distance >= length ||
        text.getNumberOfChars() !== text.textContent?.length
      )
        return;
      const transform = pathTransforms(path, distance);
      const duration = (distance / length) * cycleMs;
      const glyphs: { glyph: HTMLSpanElement; next: number }[] = [];
      let advance = raw ? distance : 0;
      let index = 0;
      const fragment = document.createDocumentFragment();
      for (const part of parts) {
        for (const character of part.text) {
          const width = text.getSubStringLength(index++, 1);
          advance += width;
          if (character === " ") continue;
          const glyph = document.createElement("span");
          glyph.textContent = character;
          if (part.filler) glyph.classList.add("speech-flow-filler");
          fragment.appendChild(glyph);
          const offset = (((advance - width / 2) % length) / length) * cycleMs;
          glyphs.push({
            glyph,
            next: offset < duration ? -offset : cycleMs - offset,
          });
        }
      }
      group.appendChild(fragment);
      text.style.visibility = "hidden";
      const origin = performance.now();
      const schedule = () => {
        const elapsed = performance.now() - origin;
        for (const item of glyphs) {
          if (item.next > elapsed + 2000) continue;
          const animation = item.glyph.animate(
            { transform, opacity: [1, 1] },
            { duration },
          );
          animation.startTime = origin + item.next;
          item.next += cycleMs;
        }
        timer = window.setTimeout(schedule, 1000);
      };
      schedule();
    };
    void document.fonts.ready.then(() => {
      if (!cancelled) timer = window.setTimeout(start, raw ? 0 : 800);
    });
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  });

  return (
    <g
      className={cn([
        "speech-flow-text",
        raw ? "speech-flow-text--raw" : "speech-flow-text--polished",
      ])}
    >
      <text
        ref={source}
        style={{ whiteSpace: "pre" }}
        textAnchor={raw ? "end" : "start"}
      >
        <textPath href={`#${pathId}`} startOffset={raw ? "100%" : "0%"}>
          {parts.map((part, i) => (
            <tspan
              key={i}
              className={part.filler ? "speech-flow-filler" : undefined}
            >
              {part.text}
            </tspan>
          ))}
        </textPath>
      </text>
      <foreignObject width="1180" height="360" overflow="visible">
        <div ref={stream} className="speech-flow-stream" />
      </foreignObject>
    </g>
  );
}
