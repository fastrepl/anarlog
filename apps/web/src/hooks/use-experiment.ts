import { useMemo, useSyncExternalStore } from "react";

import {
  EXPERIMENTS,
  type ExperimentKey,
  createExperimentSubscription,
} from "@/lib/experiments";
import { usePostHogClient, usePostHogReady } from "@/providers/posthog";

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
