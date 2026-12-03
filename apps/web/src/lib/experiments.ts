export const EXPERIMENTS = {
  downloadLayout: {
    flag: "web-download-layout",
    variants: ["control", "three-column"],
  },
} as const satisfies Record<
  string,
  { flag: string; variants: readonly [string, ...string[]] }
>;

export type ExperimentKey = keyof typeof EXPERIMENTS;
export type ExperimentVariant<K extends ExperimentKey> =
  (typeof EXPERIMENTS)[K]["variants"][number];

export function resolveExperimentVariant<K extends ExperimentKey>(
  key: K,
  flagValue: unknown,
): ExperimentVariant<K> {
  const { variants } = EXPERIMENTS[key];
  const fallback = variants[0] as ExperimentVariant<K>;
  if (typeof flagValue !== "string") {
    return fallback;
  }
  return (variants as readonly string[]).includes(flagValue)
    ? (flagValue as ExperimentVariant<K>)
    : fallback;
}

export function experimentProperties<K extends ExperimentKey>(
  key: K,
  variant: ExperimentVariant<K>,
) {
  return {
    experiment: EXPERIMENTS[key].flag,
    variant,
  };
}

export type ExperimentClient = {
  onFeatureFlags: (callback: () => void) => () => void;
  getFeatureFlag: (flag: string) => unknown;
};

export function createExperimentSubscription<K extends ExperimentKey>(
  key: K,
  client: ExperimentClient | null,
  override: string | null = null,
) {
  const { flag } = EXPERIMENTS[key];
  const fallback: { variant: ExperimentVariant<K>; ready: boolean } = {
    variant: resolveExperimentVariant(key, undefined),
    ready: false,
  };

  if (override !== null) {
    const resolved = {
      variant: resolveExperimentVariant(key, override),
      ready: true,
    };
    return {
      subscribe: () => () => {},
      getSnapshot: () => resolved,
      getServerSnapshot: () => fallback,
    };
  }

  let current = fallback;

  return {
    subscribe(onStoreChange: () => void) {
      if (!client) return () => {};
      let active = true;
      const cancel = client.onFeatureFlags(() => {
        if (!active) return;
        const nextVariant = resolveExperimentVariant(
          key,
          client.getFeatureFlag(flag),
        );
        if (current.ready && current.variant === nextVariant) return;
        current = { variant: nextVariant, ready: true };
        onStoreChange();
      });
      return () => {
        active = false;
        cancel();
      };
    },
    getSnapshot: () => current,
    getServerSnapshot: () => fallback,
  };
}
