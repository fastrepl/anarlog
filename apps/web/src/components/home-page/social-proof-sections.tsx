import { Link } from "@tanstack/react-router";
import { type CSSProperties, useState } from "react";

import { ArrowRight, XLogo } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { getResizedImageSrcSet, getResizedImageUrl } from "@/lib/image-cdn";

import { testimonialExcerptSrc, testimonials } from "./testimonials";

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
];

const mobileTestimonialSidePositions: TestimonialCardPosition[] = [
  { x: "calc(5.75rem - 100vw)", y: 0, rotate: -6, scale: 0.94 },
  { x: "calc(100vw - 5.75rem)", y: 16, rotate: 6, scale: 0.94 },
  { x: "calc(5.25rem - 100vw)", y: 44, rotate: 5, scale: 0.9 },
  { x: "calc(100vw - 5.25rem)", y: 60, rotate: -5, scale: 0.9 },
];

const desktopTestimonialPilePositions: TestimonialCardPosition[] = [
  { x: 0, y: 34, rotate: -1.5, scale: 1 },
  { x: 10, y: 44, rotate: 1.7, scale: 0.985 },
  { x: -11, y: 54, rotate: -2.2, scale: 0.97 },
  { x: 14, y: 64, rotate: 2.8, scale: 0.955 },
];

const desktopTestimonialSidePositions: TestimonialCardPosition[] = [
  { x: -430, y: 0, rotate: -7, scale: 0.9 },
  { x: 430, y: 8, rotate: 7, scale: 0.9 },
  { x: -420, y: 132, rotate: 6, scale: 0.88 },
  { x: 420, y: 140, rotate: -6, scale: 0.88 },
];

const testimonialDeckStateVersion = 3;
const testimonialDateFormat = new Intl.DateTimeFormat("en-US", {
  month: "short",
  day: "numeric",
  year: "numeric",
  timeZone: "UTC",
});

function formatTestimonialOffset(offset: TestimonialCardPosition["x"]) {
  return typeof offset === "number" ? `${offset}px` : offset;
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
  const postedOn = testimonialDateFormat.format(new Date(testimonial.postedAt));

  return (
    <article
      role="button"
      tabIndex={0}
      aria-label={ariaLabel}
      aria-description={`${testimonial.excerpt} Excerpt, ${postedOn}. ${testimonial.context}`}
      inert={covered}
      data-deck-top={top || undefined}
      onClick={onMoveToSide}
      onKeyDown={(event) => {
        if (event.target !== event.currentTarget) return;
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
        "border-color-subtle duration-slow absolute rounded-xl border bg-white p-5 text-left transition-[transform,opacity] select-none [corner-shape:squircle] motion-reduce:transition-none sm:p-5",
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

        <div className="flex flex-1 flex-col justify-center gap-2 pt-3">
          <blockquote cite={testimonial.url}>
            <picture>
              <source
                media="(min-width: 640px)"
                srcSet={testimonialExcerptSrc(testimonial.username, "wide")}
              />
              <img
                src={testimonialExcerptSrc(testimonial.username, "narrow")}
                alt={testimonial.excerpt}
                className="h-auto max-w-full"
                decoding="async"
                loading="lazy"
                draggable={false}
              />
            </picture>
          </blockquote>
          <p className="text-left text-xs leading-4 text-[#756b5d]">
            Excerpt, <time dateTime={testimonial.postedAt}>{postedOn}</time>.{" "}
            {testimonial.context}
          </p>
        </div>
      </figure>
    </article>
  );
}

const logoTrackCopies = 6;

export function CredibilityLogoMarquee() {
  return (
    <section
      className="wide:-translate-x-[calc(50%+80px)] relative left-1/2 mt-6 w-screen -translate-x-1/2 pb-2 text-center md:mt-10 md:pb-0 xl:-translate-x-[calc(50%+60px)]"
      aria-labelledby="credibility-heading"
    >
      <h2
        id="credibility-heading"
        className="text-brand-dark/85 mb-4 font-sans text-xs font-normal tracking-[0.08em] uppercase md:mb-5"
      >
        People love us at
      </h2>
      <p className="sr-only">
        {credibilityLogos.map((logo) => logo.name).join(", ")}
      </p>

      <div className="overflow-hidden [mask-image:linear-gradient(to_right,transparent,black_var(--fade),black_calc(100%-var(--fade)),transparent)] [--fade:4rem] motion-reduce:overflow-visible motion-reduce:[mask-image:none] md:[--fade:8rem]">
        <div
          className="animate-scroll-left flex w-max items-center motion-reduce:mx-auto motion-reduce:w-full motion-reduce:max-w-6xl motion-reduce:animate-none motion-reduce:justify-center motion-reduce:px-6"
          style={{ animationDuration: `${logoTrackCopies * 18}s` }}
          aria-hidden="true"
        >
          {Array.from({ length: logoTrackCopies }, (_, trackIndex) => (
            <div
              key={trackIndex}
              className={cn([
                "flex shrink-0 items-center gap-14 px-7 md:gap-20 md:px-10",
                trackIndex === 0 &&
                  "motion-reduce:w-full motion-reduce:shrink motion-reduce:flex-wrap motion-reduce:justify-center motion-reduce:gap-x-12 motion-reduce:gap-y-6 motion-reduce:px-0 md:motion-reduce:gap-x-16",
                trackIndex > 0 && "motion-reduce:hidden",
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
                    "h-6 w-auto max-w-none object-contain opacity-65 grayscale transition-[filter,opacity] hover:opacity-100 hover:grayscale-0",
                    logo.className,
                  ])}
                  draggable={false}
                />
              ))}
            </div>
          ))}
        </div>
      </div>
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
