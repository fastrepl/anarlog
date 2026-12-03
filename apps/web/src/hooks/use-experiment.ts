import { useMemo, useSyncExternalStore } from "react";

import {
  EXPERIMENTS,
  type ExperimentKey,
  createExperimentSubscription,
} from "@/lib/experiments";
import { usePostHogClient, usePostHogReady } from "@/providers/posthog";

/**
 * Resolves a PostHog experiment variant for the current visitor.
 *
 * Renders the control variant until flags load, so SSR and no-analytics
 * visitors (dev, GPC, private routes, or pre-consent) always see the baseline
 * design. Subscribes again as soon as PostHog finishes initializing after
 * in-place analytics consent, and calling `getFeatureFlag` emits
 * `$feature_flag_called` so PostHog attributes later conversions to the
 * exposed variant.
 */
export function useExperiment<K extends ExperimentKey>(key: K) {
  const client = usePostHogClient();
  const analyticsReady = usePostHogReady();
  const activeClient = analyticsReady ? client : null;
  const override =
    import.meta.env.DEV && typeof window !== "undefined"
      ? new URLSearchParams(window.location.search).get(
          `experiment.${EXPERIMENTS[key].flag}`,
        )
      : null;

  const store = useMemo(
    () => createExperimentSubscription(key, activeClient, override),
    [key, activeClient, override],
  );

  return useSyncExternalStore(
    store.subscribe,
    store.getSnapshot,
    store.getServerSnapshot,
  );
}
