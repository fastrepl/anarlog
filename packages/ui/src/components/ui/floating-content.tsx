import type { ComponentProps } from "react";

import { useSquircleRef } from "@anlg/ui/hooks/use-squircle";
import { panelSquircle } from "@anlg/ui/lib/squircle";
import { cn } from "@anlg/utils";

export const appFloatingContentClassName =
  "bg-surface-subtle text-fg border-border-subtle overflow-hidden rounded-[22px] border p-0.5 shadow-lg";

export const appFloatingMenuPanelClassName = "overflow-hidden p-1.5";
export const appFloatingItemClassName = "rounded-full";

export type FloatingContentVariant = "default" | "app";

export function AppFloatingPanel({
  className,
  ref,
  ...props
}: ComponentProps<"div">) {
  const squircleRef = useSquircleRef<HTMLDivElement>(ref, panelSquircle);
  return (
    <div
      className={cn([
        "bg-surface text-fg border-border-subtle rounded-[20px] border",
        className,
      ])}
      {...props}
      ref={squircleRef}
    />
  );
}
