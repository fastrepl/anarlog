import { createServerFn } from "@tanstack/react-start";

import { env } from "../env";
import { createStarCache, fetchGitHubStars } from "../lib/github-stars";

declare const __BUILD_GITHUB_STARS__: number | null;

const readStars = createStarCache(
  () => fetchGitHubStars(env.GITHUB_TOKEN),
  __BUILD_GITHUB_STARS__,
);

export const getGitHubStars = createServerFn({ method: "GET" }).handler(
  async () => readStars(),
);
