type Home = { kind: "personal" | "device"; isDefault?: boolean };

export function visibleNoteHome<T extends Home>(
  home: T | null | undefined,
  pro: boolean,
): T | null {
  if (!home) return null;
  return pro || home.kind === "device" ? home : null;
}

export function defaultHomeChoices<T extends Home>(
  homes: readonly T[],
  pro: boolean,
): T[] {
  if (pro) return [...homes];
  if (!homes.some((home) => home.isDefault && home.kind === "device"))
    return [];
  return homes.filter((home) => home.kind === "personal" || home.isDefault);
}
