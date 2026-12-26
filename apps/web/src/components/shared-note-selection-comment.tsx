import {
  autoUpdate,
  computePosition,
  flip,
  offset,
  shift,
} from "@floating-ui/dom";
import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";

import { ChatCenteredDots } from "@anlg/ui/components/icons";
import { buttonVariants } from "@anlg/ui/components/ui/button";

export type SelectionRect = {
  left: number;
  top: number;
  right: number;
  bottom: number;
};

export function SharedNoteSelectionComment({
  onStart,
  rect,
  visible,
}: {
  rect: SelectionRect | null;
  visible: boolean;
  onStart: () => void;
}) {
  const [pill, setPill] = useState<HTMLButtonElement | null>(null);
  const rectRef = useRef(rect);
  rectRef.current = rect;

  const active = visible && rect !== null;

  useEffect(() => {
    if (!pill || !active) return;
    const reference = {
      getBoundingClientRect: () => {
        const current = rectRef.current ?? {
          bottom: 0,
          left: 0,
          right: 0,
          top: 0,
        };
        return {
          ...current,
          x: current.left,
          y: current.top,
          width: current.right - current.left,
          height: current.bottom - current.top,
        };
      },
    };
    const update = () => {
      void computePosition(reference, pill, {
        middleware: [offset(8), flip(), shift({ padding: 8 })],
        placement: "top",
        strategy: "fixed",
      }).then(({ x, y }) => {
        pill.style.left = `${x}px`;
        pill.style.top = `${y}px`;
        pill.style.visibility = "visible";
      });
    };
    return autoUpdate(reference, pill, update);
  }, [pill, active, rect]);

  if (!active) return null;

  return createPortal(
    <button
      ref={setPill}
      type="button"
      style={{ left: 0, position: "fixed", top: 0, visibility: "hidden" }}
      className={buttonVariants({
        variant: "outline",
        size: "sm",
        className: "z-50 shadow-md",
      })}
      onMouseDown={(event) => event.preventDefault()}
      onClick={onStart}
    >
      <ChatCenteredDots className="size-4" aria-hidden="true" />
      Comment
    </button>,
    document.body,
  );
}
