import {
  useSmoothCorners,
  type EffectsConfig,
  type SmoothCornerOptions,
} from "@lisse/react";
import { useCallback, useRef, type Ref } from "react";

import { controlSquircle } from "@anlg/ui/lib/squircle";

export function useSquircleRef<T extends HTMLElement>(
  forwardedRef?: Ref<T>,
  corners: SmoothCornerOptions = controlSquircle,
  effects?: EffectsConfig,
) {
  const localRef = useRef<T | null>(null);
  const fallbackRadius =
    "radius" in corners && typeof corners.radius === "number"
      ? `${corners.radius}px`
      : `${controlSquircle.radius}px`;

  useSmoothCorners(localRef, corners, {
    autoEffects: true,
    effects,
    fallbackBorderRadius: fallbackRadius,
  });

  return useCallback(
    (node: T | null) => {
      localRef.current = node;
      if (typeof forwardedRef === "function") {
        forwardedRef(node);
      } else if (forwardedRef) {
        forwardedRef.current = node;
      }
    },
    [forwardedRef],
  );
}
