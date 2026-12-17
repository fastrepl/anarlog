import { type RefObject, useState } from "react";

import { useMountEffect } from "@/hooks/useMountEffect";

export function useMotionInView(ref: RefObject<Element | null>) {
  const [playing, setPlaying] = useState(false);

  useMountEffect(() => {
    const element = ref.current;
    if (!element) return;

    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)");
    let visible = false;
    const update = () =>
      setPlaying(visible && !reduced.matches && !document.hidden);
    const observer = new IntersectionObserver(([entry]) => {
      visible = entry.isIntersecting;
      update();
    });
    observer.observe(element);
    reduced.addEventListener("change", update);
    document.addEventListener("visibilitychange", update);
    return () => {
      observer.disconnect();
      reduced.removeEventListener("change", update);
      document.removeEventListener("visibilitychange", update);
    };
  });

  return playing;
}
