type Home = { kind: "personal" | "device"; isDefault?: boolean };

export function visibleNoteHome<T extends Home>(
  home: T | null | undefined,
  access: { signedIn: boolean; pro: boolean },
): T | null {
  if (!home || !access.signedIn) return null;
  return access.pro || home.kind === "device" ? home : null;
}

export function defaultHomeChoices<T extends Home>(
  homes: readonly T[],
  access: { signedIn: boolean; pro: boolean },
): T[] {
  if (!access.signedIn) return [];
  if (access.pro) return [...homes];
  if (!homes.some((home) => home.isDefault && home.kind === "device"))
    return [];
  return homes.filter((home) => home.kind === "personal" || home.isDefault);
}
