import { cn } from "@anlg/utils";

export const fieldClassName = cn([
  "border-border-subtle bg-surface text-fg h-11 w-full rounded-full border px-4 text-base sm:text-sm",
  "placeholder:text-fg-secondary hover:border-border transition-[border-color,box-shadow]",
  "focus:border-brand-dark focus:ring-fg/10 focus:ring-2 focus:outline-hidden",
  "disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-red-500",
]);

export const textActionClassName = cn([
  "text-brand-dark hover:text-fg inline-flex cursor-pointer items-center gap-1 rounded-sm text-sm underline-offset-4 transition-colors hover:underline",
  "focus-visible:outline-brand-dark focus-visible:outline-2 focus-visible:outline-offset-2",
  "disabled:cursor-not-allowed disabled:opacity-50",
]);

export const segmentedGroupClassName =
  "bg-surface-subtle flex rounded-full p-0.5";

export function segmentedItemClassName(selected: boolean) {
  return cn([
    "flex-1 cursor-pointer rounded-full text-center font-medium whitespace-nowrap transition-colors",
    "focus-visible:outline-brand-dark focus-visible:outline-2 focus-visible:outline-offset-2",
    selected ? "bg-surface text-fg shadow-sm" : "text-brand-dark hover:text-fg",
  ]);
}

export function chipClassName(selected: boolean) {
  return cn([
    "inline-flex h-9 shrink-0 cursor-pointer items-center gap-1.5 rounded-full border px-4 text-sm font-medium whitespace-nowrap transition-colors",
    "focus-visible:outline-brand-dark focus-visible:outline-2 focus-visible:outline-offset-2",
    selected
      ? "border-border bg-surface-subtle text-fg"
      : "border-border-subtle bg-surface text-brand-dark hover:bg-surface-subtle hover:text-fg",
  ]);
}
