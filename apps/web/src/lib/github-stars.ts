const REPO = "fastrepl/anarlog";
const HOUR = 60 * 60 * 1000;

function validCount(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

export async function fetchGitHubStars(token?: string): Promise<number | null> {
  try {
    const response = await fetch(`https://api.github.com/repos/${REPO}`, {
      headers: {
        Accept: "application/vnd.github+json",
        "User-Agent": "Anarlog-Web",
        "X-GitHub-Api-Version": "2022-11-28",
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      signal: AbortSignal.timeout(3000),
    });
    if (response.ok) {
      const data = (await response.json()) as { stargazers_count?: unknown };
      if (validCount(data.stargazers_count)) return data.stargazers_count;
    }
  } catch (error) {
    console.error("Failed to fetch GitHub stars from API:", error);
  }

  try {
    const response = await fetch(`https://github.com/${REPO}`, {
      headers: { Accept: "text/html", "User-Agent": "Anarlog-Web" },
      signal: AbortSignal.timeout(3000),
    });
    if (!response.ok) return null;
    const html = await response.text();
    const counter = /id="repo-stars-counter-star"[^>]*/.exec(html)?.[0];
    const raw =
      /title="([0-9,]+)"/.exec(counter ?? "")?.[1] ??
      /aria-label="([0-9,]+)\s+users starred this repository"/.exec(
        counter ?? "",
      )?.[1];
    const stars = Number(raw?.replaceAll(",", ""));
    return validCount(stars) ? stars : null;
  } catch (error) {
    console.error("Failed to fetch GitHub stars from repo page:", error);
    return null;
  }
}

export function createStarCache(
  refresh: () => Promise<number | null>,
  buildStars: number | null,
) {
  let lastKnown = buildStars;
  let retryAt = 0;
  let pending: Promise<number | null> | undefined;

  async function update() {
    const stars = await refresh();
    if (stars !== null) lastKnown = stars;
    retryAt = Date.now() + (stars === null ? 60_000 : HOUR);
    return lastKnown;
  }

  return async () => {
    if (Date.now() < retryAt) return lastKnown;
    pending ??= update().finally(() => {
      pending = undefined;
    });
    return pending;
  };
}
