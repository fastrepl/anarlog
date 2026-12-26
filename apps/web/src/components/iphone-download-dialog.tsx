import type { RefObject } from "react";
import { encode } from "uqr";

import { ArrowUpRight } from "@anlg/ui/components/icons";
import { buttonVariants } from "@anlg/ui/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
} from "@anlg/ui/components/ui/dialog";

import { iphoneDownload } from "@/lib/download";

export function IphoneDownloadDialog({
  open,
  onOpenChange,
  returnFocusRef,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  returnFocusRef: RefObject<HTMLElement | null>;
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        overlayClassName="bg-black/30"
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          returnFocusRef.current?.focus();
        }}
        className="w-[calc(100vw-2.5rem)] max-w-[22rem] gap-5 text-left"
      >
        <div className="flex flex-col gap-2 pr-6">
          <span className="text-brand-dark text-xs font-medium">
            {iphoneDownload.label}
          </span>
          <DialogTitle className="text-color text-xl font-semibold tracking-tight">
            Anarlog for iPhone
          </DialogTitle>
          <DialogDescription className="text-brand-dark text-sm leading-relaxed">
            {iphoneDownload.description}
          </DialogDescription>
        </div>
        <div className="border-color-subtle text-color mx-auto rounded-2xl border bg-white p-3">
          <QrCode value={iphoneDownload.url} className="size-48" />
        </div>
        <a
          href={iphoneDownload.url}
          target="_blank"
          rel="noopener noreferrer"
          className={buttonVariants({ size: "lg" })}
        >
          <span>{iphoneDownload.actionLabel}</span>
          <ArrowUpRight size={16} aria-hidden="true" />
        </a>
      </DialogContent>
    </Dialog>
  );
}

function QrCode({ value, className }: { value: string; className: string }) {
  const { size, data } = encode(value, { ecc: "M", border: 0 });
  const path = data
    .flatMap((row, y) =>
      row.map((dark, x) => (dark ? `M${x} ${y}h1v1h-1z` : "")),
    )
    .join("");

  return (
    <svg
      viewBox={`0 0 ${size} ${size}`}
      shapeRendering="crispEdges"
      role="img"
      aria-label={`QR code for ${value}`}
      className={className}
    >
      <path d={path} fill="currentColor" />
    </svg>
  );
}
