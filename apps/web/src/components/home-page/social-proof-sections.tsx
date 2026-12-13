import { Link } from "@tanstack/react-router";
import { type CSSProperties, useId, useState } from "react";

import { ArrowRight, XLogo } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { useMountEffect } from "@/hooks/useMountEffect";
import { assetUrl } from "@/lib/asset-url";
import { getResizedImageSrcSet, getResizedImageUrl } from "@/lib/image-cdn";

// `width`/`height` are the intrinsic dimensions of each asset so the browser
// can reserve the correct aspect ratio before the image loads (CLS). CSS still
// controls the rendered size. `resizeWidth` routes oversized bitmap logos
// through the Netlify Image CDN at ~2x their rendered width.
const credibilityLogos: {
  name: string;
  src: string;
  width: number;
  height: number;
  className?: string;
  resizeWidth?: number;
}[] = [
  {
    name: "Databricks",
    src: "/icons/databricks.svg",
    width: 276,
    height: 42,
    className: "max-h-5",
  },
  {
    name: "Cloudflare",
    src: "/icons/cloudflare.png",
    width: 1556,
    height: 704,
    resizeWidth: 106,
  },
  {
    name: "Amazon",
    src: "/icons/amazon.svg",
    width: 399,
    height: 133,
    className: "max-h-5",
  },
  {
    name: "Meta",
    src: "/icons/meta.svg",
    width: 256,
    height: 171,
    className: "max-h-5",
  },
  { name: "Y Combinator", src: "/icons/yc.svg", width: 64, height: 64 },
  {
    name: "Palantir",
    src: "/icons/palantir.svg",
    width: 210,
    height: 51,
    className: "max-h-5",
  },
  {
    name: "Apple",
    src: "/icons/apple.svg",
    width: 42,
    height: 51,
    className: "max-h-5",
  },
  {
    name: "Disney",
    src: "/icons/disney.svg",
    width: 155,
    height: 66,
    className: "max-h-5",
  },
  {
    name: "Richmond American",
    src: "/icons/richmond_american.svg",
    width: 165,
    height: 51,
    className: "max-h-5",
  },
  {
    name: "Adobe",
    src: "/icons/adobe.svg",
    width: 66,
    height: 17,
    className: "max-h-5",
  },
  {
    name: "Wayfair",
    src: "/icons/wayfair.svg",
    width: 630,
    height: 150,
    className: "max-h-5",
  },
  {
    name: "Bain & Company",
    src: "/icons/bain.svg",
    width: 547,
    height: 60,
    className: "max-h-5",
  },
  {
    name: "McKinsey & Company",
    src: "/icons/mckinsey.png",
    width: 960,
    height: 297,
    className: "max-h-5",
    resizeWidth: 130,
  },
];

const testimonials = [
  {
    quote: "Anarlog is great and local.",
    author: "Tobi Lutke",
    username: "tobi",
    avatar: assetUrl("anarlog/blog/testimonials/tobi.jpg"),
    url: "https://x.com/tobi/status/1983892259230699921",
  },
  {
    quote: "Anarlog is worth a look.",
    author: "Anand Chowdhary",
    username: "AnandChowdhary",
    avatar: assetUrl("anarlog/blog/testimonials/anand.jpg"),
    url: "https://x.com/AnandChowdhary/status/1997980479698723119",
  },
  {
    quote: "Anarlog is one of my favorite AI secret weapons.",
    author: "James Koshigoe",
    username: "JamesKoshigoe",
    avatar: assetUrl("anarlog/blog/testimonials/james-k.jpg"),
    url: "https://x.com/JamesKoshigoe/status/2024676687980671195",
  },
  {
    quote: "Really liking Anarlog. Open access to my data and a GPL codebase!",
    author: "James LePage",
    username: "jameswlepage",
    avatar: assetUrl("anarlog/blog/testimonials/james-l.jpg"),
    url: "https://x.com/jameswlepage/status/2042780872693166169",
  },
  {
    quote:
      "I love the flexibility that Anarlog gives me to integrate personal notes with AI summaries.",
    author: "Tom Yang",
    username: "tomyang11_",
    avatar: assetUrl("anarlog/blog/testimonials/tom.jpg"),
    url: "https://twitter.com/tomyang11_/status/1956395933538902092",
  },
];

type TestimonialCardPosition = {
  x: number | string;
  y: number;
  rotate: number;
  scale: number;
};

const mobileTestimonialPilePositions: TestimonialCardPosition[] = [
  { x: 0, y: 0, rotate: -0.5, scale: 1 },
  { x: 7, y: 12, rotate: 1.1, scale: 0.985 },
  { x: -7, y: 24, rotate: -1.4, scale: 0.97 },
  { x: 9, y: 36, rotate: 1.7, scale: 0.955 },
  { x: -9, y: 48, rotate: -1.7, scale: 0.94 },
];

const mobileTestimonialSidePositions: TestimonialCardPosition[] = [
  { x: "calc(5.75rem - 100vw)", y: 0, rotate: -6, scale: 0.94 },
  { x: "calc(100vw - 5.75rem)", y: 16, rotate: 6, scale: 0.94 },
  { x: "calc(5.25rem - 100vw)", y: 44, rotate: 5, scale: 0.9 },
  { x: "calc(100vw - 5.25rem)", y: 60, rotate: -5, scale: 0.9 },
  { x: "calc(5.75rem - 100vw)", y: 80, rotate: -2.5, scale: 0.86 },
];

const desktopTestimonialPilePositions: TestimonialCardPosition[] = [
  { x: 0, y: 34, rotate: -1.5, scale: 1 },
  { x: 10, y: 44, rotate: 1.7, scale: 0.985 },
  { x: -11, y: 54, rotate: -2.2, scale: 0.97 },
  { x: 14, y: 64, rotate: 2.8, scale: 0.955 },
  { x: -14, y: 74, rotate: -3, scale: 0.94 },
];

const desktopTestimonialSidePositions: TestimonialCardPosition[] = [
  { x: -430, y: 0, rotate: -7, scale: 0.9 },
  { x: 430, y: 8, rotate: 7, scale: 0.9 },
  { x: -420, y: 132, rotate: 6, scale: 0.88 },
  { x: 420, y: 140, rotate: -6, scale: 0.88 },
  { x: -430, y: 74, rotate: -3, scale: 0.82 },
];

const testimonialDeckStateVersion = 3;
const testimonialNameContext =
  "Name context: Hyprnote became Char, then Anarlog.";

function formatTestimonialOffset(offset: TestimonialCardPosition["x"]) {
  return typeof offset === "number" ? `${offset}px` : offset;
}

function renderPullQuote(quote: string) {
  return quote.split(/(Anarlog)/g).map((part, index) => {
    if (part !== "Anarlog") return part;

    return <TestimonialName key={index} name={part} />;
  });
}

function TestimonialName({ name }: { name: string }) {
  const tooltipId = useId();
  const [tooltip, setTooltip] = useState({
    hovered: false,
    focused: false,
    dismissed: false,
    align: "left" as "left" | "right",
  });
  const open = (tooltip.hovered || tooltip.focused) && !tooltip.dismissed;

  useMountEffect(() => {
    const dismiss = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      setTooltip((current) =>
        (current.hovered || current.focused) && !current.dismissed
          ? { ...current, dismissed: true }
          : current,
      );
    };
    document.addEventListener("keydown", dismiss);
    return () => document.removeEventListener("keydown", dismiss);
  });

  const show = (
    element: HTMLElement,
    trigger: { hovered: true } | { focused: true },
  ) => {
    const card = element.closest("article")?.getBoundingClientRect();
    const word = element.getBoundingClientRect();
    const align =
      card && word.left + word.width / 2 > card.left + card.width / 2
        ? "right"
        : "left";
    setTooltip((current) => ({
      ...current,
      ...trigger,
      dismissed: false,
      align,
    }));
  };

  return (
    <span
      className="relative inline-block"
      onPointerEnter={(event) => {
        if (event.pointerType === "mouse") {
          show(event.currentTarget, { hovered: true });
        }
      }}
      onPointerLeave={(event) => {
        if (event.pointerType === "mouse") {
          setTooltip((current) => ({ ...current, hovered: false }));
        }
      }}
      onClick={(event) => event.stopPropagation()}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.stopPropagation();
        }
      }}
    >
      <button
        type="button"
        aria-describedby={tooltipId}
        onFocus={(event) => show(event.currentTarget, { focused: true })}
        onBlur={() => setTooltip((current) => ({ ...current, focused: false }))}
        onClick={(event) => {
          event.currentTarget.focus();
          show(event.currentTarget, { focused: true });
        }}
        className="focus-visible:outline-fg cursor-help rounded-xs [font-family:inherit] focus-visible:outline-2 focus-visible:outline-offset-2"
      >
        <mark className="rounded-xs bg-[#fff0b3] box-decoration-clone px-1 py-0.5 text-[#181613] underline decoration-dotted underline-offset-4">
          {name}
        </mark>
      </button>
      <span
        role="tooltip"
        id={tooltipId}
        hidden={!open}
        className={cn([
          "absolute bottom-full z-10 w-max max-w-52 pb-2",
          tooltip.align === "right" ? "right-0" : "left-0",
        ])}
      >
        <span className="bg-fg text-surface block rounded-lg px-3 py-2 text-xs leading-5 font-medium shadow-lg">
          {testimonialNameContext}
        </span>
      </span>
    </span>
  );
}

function TestimonialTweetCard({
  testimonial,
  ariaLabel,
  className,
  style,
  covered,
  top,
  onMoveToSide,
}: {
  testimonial: (typeof testimonials)[number];
  ariaLabel: string;
  className?: string;
  style?: CSSProperties;
  covered: boolean;
  top: boolean;
  onMoveToSide: () => void;
}) {
  return (
    <article
      role="button"
      tabIndex={0}
      aria-label={ariaLabel}
      inert={covered}
      data-deck-top={top || undefined}
      onClick={onMoveToSide}
      onKeyDown={(event) => {
        if (event.key !== "Enter" && event.key !== " ") return;

        event.preventDefault();
        const deck = event.currentTarget.parentElement;
        onMoveToSide();
        if (!top) return;
        requestAnimationFrame(() => {
          const nextCard = deck?.querySelector<HTMLElement>("[data-deck-top]");
          (nextCard ?? deck?.parentElement?.querySelector("a"))?.focus();
        });
      }}
      className={cn([
        "border-color-subtle absolute rounded-xl border bg-white p-5 text-left transition-[transform,box-shadow,opacity] duration-75 select-none [corner-shape:squircle] motion-reduce:transition-none sm:p-5",
        className,
      ])}
      style={style}
    >
      <figure className="flex h-full flex-col">
        <figcaption className="flex items-start justify-between gap-4">
          <div className="flex min-w-0 items-center gap-3">
            <img
              src={getResizedImageUrl(testimonial.avatar, {
                width: 48,
                height: 48,
              })}
              srcSet={getResizedImageSrcSet(testimonial.avatar, 48)}
              alt={`${testimonial.author} profile photo`}
              width={48}
              height={48}
              className="size-12 rounded-full object-cover shadow-sm"
              decoding="async"
              loading="lazy"
            />
            <div className="min-w-0">
              <p className="truncate text-sm font-semibold text-[#181613]">
                {testimonial.author}
              </p>
              <p className="truncate text-sm leading-5 text-[#756b5d]">
                @{testimonial.username}
              </p>
            </div>
          </div>

          <a
            href={testimonial.url}
            target="_blank"
            rel="noreferrer"
            aria-label={`View ${testimonial.author} post on X`}
            onClick={(event) => event.stopPropagation()}
            className="inline-flex size-9 shrink-0 items-center justify-center rounded-full text-[#181613] transition-colors hover:bg-[#f7f4ef]"
          >
            <XLogo size={15} aria-hidden="true" />
          </a>
        </figcaption>

        <blockquote className="flex flex-1 items-center justify-start py-3">
          <p className="text-left text-lg leading-[1.25] font-semibold text-balance text-[#181613]">
            {renderPullQuote(testimonial.quote)}
          </p>
        </blockquote>
      </figure>
    </article>
  );
}

export function CredibilityLogoMarquee() {
  return (
    <section
      className="relative mt-6 pt-0 pb-2 text-center min-[900px]:mt-20 md:pb-0"
      aria-labelledby="credibility-heading"
    >
      <p className="sr-only">
        {credibilityLogos.map((logo) => logo.name).join(", ")}
      </p>
      <div
        className="pointer-events-none absolute -top-[4.4rem] left-1/2 z-20 h-20 w-[15rem] -translate-x-[160%] text-neutral-950 max-[899px]:hidden"
        aria-hidden="true"
      >
        <p className="text-brand-dark absolute top-2 left-0 w-max font-sans text-xs leading-none font-medium tracking-[0.06em] whitespace-nowrap uppercase">
          people love us at
        </p>
        <ArrowRight
          className="absolute top-[1.65rem] left-[1.15rem] h-[2.9rem] w-[4.65rem] rotate-90 text-neutral-950"
          aria-hidden="true"
        />
      </div>

      <div className="relative left-1/2 w-[100cqw] -translate-x-1/2 overflow-hidden [mask-image:linear-gradient(to_right,transparent,black_var(--fade),black_calc(100%-var(--fade)),transparent)] [--fade:4rem] motion-reduce:overflow-visible motion-reduce:[mask-image:none] md:[--fade:8rem]">
        <div
          className="animate-scroll-left flex w-max items-center motion-reduce:mx-auto motion-reduce:w-full motion-reduce:max-w-6xl motion-reduce:animate-none motion-reduce:justify-center motion-reduce:px-6"
          style={{ animationDuration: "36s" }}
          aria-hidden="true"
        >
          {[0, 1].map((trackIndex) => (
            <div
              key={trackIndex}
              className={cn([
                "flex shrink-0 items-center gap-14 px-7 md:gap-20 md:px-10",
                trackIndex === 0 &&
                  "motion-reduce:w-full motion-reduce:shrink motion-reduce:flex-wrap motion-reduce:justify-center motion-reduce:gap-x-12 motion-reduce:gap-y-6 motion-reduce:px-0 md:motion-reduce:gap-x-16",
                trackIndex === 1 && "motion-reduce:hidden",
              ])}
            >
              {credibilityLogos.map((logo) => (
                <img
                  key={`${trackIndex}-${logo.name}`}
                  src={
                    logo.resizeWidth
                      ? getResizedImageUrl(logo.src, {
                          width: logo.resizeWidth,
                        })
                      : logo.src
                  }
                  width={logo.width}
                  height={logo.height}
                  alt=""
                  className={cn([
                    "h-6 w-auto max-w-none object-contain opacity-65 grayscale transition-[filter,opacity] duration-75 hover:opacity-100 hover:grayscale-0",
                    logo.className,
                  ])}
                  draggable={false}
                />
              ))}
            </div>
          ))}
        </div>
      </div>
      <h2
        id="credibility-heading"
        className="text-brand-dark mt-2 font-sans text-xs leading-none font-medium tracking-[0.06em] uppercase min-[900px]:sr-only"
      >
        people love us at
      </h2>
    </section>
  );
}

export function TestimonialsSection() {
  const [testimonialDeckState, setTestimonialDeckState] = useState({
    version: testimonialDeckStateVersion,
    movedIndexes: [] as number[],
  });
  const movedTestimonialIndexes =
    testimonialDeckState.version === testimonialDeckStateVersion
      ? testimonialDeckState.movedIndexes
      : [];
  const movedTestimonialSet = new Set(movedTestimonialIndexes);
  const remainingTestimonialIndexes = testimonials
    .map((_, index) => index)
    .filter((index) => !movedTestimonialSet.has(index));

  const handleMoveToSide = (itemIndex: number) => {
    setTestimonialDeckState((currentState) => {
      const currentIndexes =
        currentState.version === testimonialDeckStateVersion
          ? currentState.movedIndexes
          : [];

      if (currentIndexes.includes(itemIndex)) return currentState;

      return {
        version: testimonialDeckStateVersion,
        movedIndexes: [...currentIndexes, itemIndex],
      };
    });
  };

  return (
    <section className="pt-8 pb-16 md:pt-10 md:pb-20">
      <div>
        <h2 className="text-color text-2xl leading-tight tracking-wide md:text-4xl">
          What people say
        </h2>
        <p className="mx-auto mt-6 max-w-2xl text-lg leading-8 text-[#4f4940]">
          It's clear they love Anarlog.
        </p>
      </div>

      <div className="relative left-1/2 mx-auto mt-8 h-[19rem] w-[100cqw] max-w-[980px] -translate-x-1/2 overflow-visible px-5 sm:h-[18rem]">
        <div className="absolute top-0 left-1/2 z-0 flex h-[15.5rem] w-[calc(100%-2.5rem)] max-w-[380px] -translate-x-1/2 flex-col items-center justify-center text-center sm:h-[13.5rem] sm:w-[380px] sm:translate-y-[34px]">
          <p className="text-2xl leading-tight font-semibold tracking-tight text-[#181613] sm:text-3xl">
            Try for yourself.
          </p>
          <div className="mt-6 flex items-center justify-center">
            <Link
              to="/download/"
              className="inline-flex items-center gap-2 rounded-full bg-[#181613] px-5 py-3 text-sm font-medium text-white transition-colors hover:bg-[#4f4940]"
            >
              Start using for free
              <ArrowRight size={16} weight="bold" aria-hidden="true" />
            </Link>
          </div>
        </div>

        <div className="sm:hidden">
          {testimonials.map((testimonial, itemIndex) => {
            const movedIndex = movedTestimonialIndexes.indexOf(itemIndex);
            const isMoved = movedIndex >= 0;
            const remainingIndex =
              remainingTestimonialIndexes.indexOf(itemIndex);
            const pilePosition = isMoved
              ? mobileTestimonialSidePositions[
                  movedIndex % mobileTestimonialSidePositions.length
                ]
              : mobileTestimonialPilePositions[
                  Math.max(remainingIndex, 0) %
                    mobileTestimonialPilePositions.length
                ];

            return (
              <TestimonialTweetCard
                key={itemIndex}
                testimonial={testimonial}
                ariaLabel={`Move ${testimonial.author} testimonial to the side`}
                covered={isMoved || remainingIndex > 0}
                top={!isMoved && remainingIndex === 0}
                onMoveToSide={() => handleMoveToSide(itemIndex)}
                className={cn([
                  "top-0 left-1/2 h-[15.5rem] w-[calc(100%-2.5rem)] cursor-pointer shadow-[0_24px_60px_rgba(24,22,19,0.14)] hover:shadow-[0_30px_75px_rgba(24,22,19,0.16)]",
                  isMoved || remainingIndex > 0 ? "pointer-events-none" : "",
                ])}
                style={{
                  transform: `translate(calc(-50% + ${formatTestimonialOffset(pilePosition.x)}), ${pilePosition.y}px) scale(${pilePosition.scale}) rotate(${pilePosition.rotate}deg)`,
                  transformOrigin: "top center",
                  zIndex: isMoved
                    ? 20 + movedIndex
                    : 40 + remainingTestimonialIndexes.length - remainingIndex,
                }}
              />
            );
          })}
        </div>

        <div className="hidden sm:block">
          {testimonials.map((testimonial, itemIndex) => {
            const movedIndex = movedTestimonialIndexes.indexOf(itemIndex);
            const isMoved = movedIndex >= 0;
            const remainingIndex =
              remainingTestimonialIndexes.indexOf(itemIndex);
            const pilePosition = isMoved
              ? desktopTestimonialSidePositions[
                  movedIndex % desktopTestimonialSidePositions.length
                ]
              : desktopTestimonialPilePositions[
                  Math.max(remainingIndex, 0) %
                    desktopTestimonialPilePositions.length
                ];

            return (
              <TestimonialTweetCard
                key={itemIndex}
                testimonial={testimonial}
                ariaLabel={`Move ${testimonial.author} testimonial to the side`}
                covered={!isMoved && remainingIndex > 0}
                top={!isMoved && remainingIndex === 0}
                onMoveToSide={() => handleMoveToSide(itemIndex)}
                className={cn([
                  "top-0 left-1/2 h-[13.5rem] w-[380px] cursor-pointer",
                  !isMoved && remainingIndex === 0
                    ? "shadow-[0_24px_60px_rgba(24,22,19,0.14)] hover:shadow-[0_30px_75px_rgba(24,22,19,0.16)]"
                    : "shadow-[0_14px_36px_rgba(24,22,19,0.1)] hover:shadow-[0_18px_44px_rgba(24,22,19,0.13)]",
                ])}
                style={{
                  transform: `translate(calc(-50% + ${formatTestimonialOffset(pilePosition.x)}), ${pilePosition.y}px) scale(${pilePosition.scale}) rotate(${pilePosition.rotate}deg)`,
                  transformOrigin: "top center",
                  zIndex: isMoved
                    ? 20 + movedIndex
                    : 40 + remainingTestimonialIndexes.length - remainingIndex,
                }}
              />
            );
          })}
        </div>
      </div>
    </section>
  );
}
