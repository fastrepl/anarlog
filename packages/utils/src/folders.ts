const MAX_FOLDER_PATH_LENGTH = 200;
const MAX_FOLDER_SEGMENT_LENGTH = 80;

export function normalizeFolderPath(path: string): string | null {
  const replaced = path.replace(/\\/g, "/").trim();
  if (!replaced) {
    return "";
  }

  if (replaced.startsWith("/")) {
    return null;
  }

  const segments: string[] = [];
  for (const raw of replaced.replace(/\/+$/u, "").split("/")) {
    if (!raw || raw === "." || raw === "..") {
      return null;
    }
    if (raw.length > MAX_FOLDER_SEGMENT_LENGTH) {
      return null;
    }
    segments.push(raw);
  }

  if (segments.length === 0) {
    return "";
  }

  const normalized = segments.join("/");
  if (normalized.length > MAX_FOLDER_PATH_LENGTH) {
    return null;
  }

  return normalized;
}

export function collectFolderPaths(paths: Iterable<string>): string[] {
  const collected = new Set<string>();

  for (const path of paths) {
    const normalized = normalizeFolderPath(path);
    if (!normalized) {
      continue;
    }

    const segments = normalized.split("/");
    let acc = "";
    for (const segment of segments) {
      acc = acc ? `${acc}/${segment}` : segment;
      collected.add(acc);
    }
  }

  return [...collected].sort((left, right) => left.localeCompare(right));
}

export function ancestorFolderPaths(folderPath: string): string[] {
  const normalized = normalizeFolderPath(folderPath);
  if (!normalized) {
    return [];
  }

  const segments = normalized.split("/");
  const ancestors: string[] = [];
  let acc = "";
  for (const segment of segments) {
    acc = acc ? `${acc}/${segment}` : segment;
    ancestors.push(acc);
  }
  return ancestors;
}
