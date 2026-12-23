import { buttonVariants } from "@anlg/ui/components/ui/button";
import { cn } from "@anlg/utils";

export const accountCardClassName = cn([
  "border-border-subtle bg-surface overflow-hidden rounded-3xl border",
  "shadow-[0_18px_50px_rgba(24,22,19,0.08)]",
]);

export const accountPillPrimaryClassName = buttonVariants();

export const accountPillSecondaryClassName = buttonVariants({
  variant: "outline",
});

export const accountPillDangerClassName = buttonVariants({
  variant: "destructive-outline",
});

export const accountMenuTriggerClassName = cn([
  buttonVariants({ variant: "ghost", size: "icon" }),
  "data-[state=open]:bg-surface-subtle shrink-0",
]);
