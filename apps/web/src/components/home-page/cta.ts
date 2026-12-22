import { cn } from "@anlg/utils";

export const ctaFrameClassName = cn([
  "inline-flex h-12 items-center rounded-full text-sm whitespace-nowrap sm:h-14 sm:text-base",
  "shadow-md ring-1 ring-white/40 transition-transform hover:scale-[102%] active:scale-[98%]",
]);

export const ctaFillClassName = cn([
  "bg-linear-to-t from-stone-600 to-stone-500 text-white",
  "focus-visible:outline-brand-dark focus-visible:z-10 focus-visible:outline-2 focus-visible:outline-offset-2",
]);

export const primaryCtaClassName = cn([
  ctaFrameClassName,
  ctaFillClassName,
  "gap-2 px-6 sm:px-8",
]);
