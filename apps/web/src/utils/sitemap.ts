import * as fs from "fs";
import * as path from "path";
import { type Sitemap } from "tanstack-router-sitemap";

import { type FileRouteTypes } from "@/routeTree.gen";

import { localizedLandings } from "../lib/landing-languages.ts";

export type TRoutes = FileRouteTypes["fullPaths"];

function getArticleSlugs(): string[] {
  const dir = path.resolve(process.cwd(), "content/articles");
  try {
    return fs
      .readdirSync(dir)
      .filter((f) => f.endsWith(".mdx"))
      .map((f) => f.replace(/\.mdx$/, ""));
  } catch {
    return [];
  }
}

export function getSitemap(): Sitemap<TRoutes | "/security/" | "/about/"> {
  const slugs = getArticleSlugs();

  return {
    siteUrl: "https://anarlog.so",
    defaultPriority: 0.5,
    defaultChangeFreq: "monthly",
    routes: {
      ...Object.fromEntries(
        localizedLandings.map(({ path }) => [
          path,
          {
            priority: 0.8,
            changeFrequency: "monthly",
          },
        ]),
      ),
      "/": {
        priority: 1.0,
        changeFrequency: "monthly",
      },
      "/about/": {
        priority: 0.8,
        changeFrequency: "monthly",
      },
      "/blog/": {
        priority: 0.8,
        changeFrequency: "weekly",
      },
      "/guides/transcription/": {
        priority: 0.8,
        changeFrequency: "monthly",
      },
      "/changelog/": {
        priority: 0.7,
        changeFrequency: "weekly",
      },
      "/download/": {
        priority: 0.9,
        changeFrequency: "weekly",
      },
      "/enterprise/": {
        priority: 0.8,
        changeFrequency: "monthly",
      },
      "/eu/": {
        priority: 0.8,
        changeFrequency: "monthly",
      },
      "/security/": {
        priority: 0.8,
        changeFrequency: "monthly",
      },
      "/pricing/": {
        priority: 0.9,
        changeFrequency: "monthly",
      },
      "/yc/": {
        priority: 0.7,
        changeFrequency: "monthly",
      },
      "/changelog/$version": [],
      "/changelog/$stream/$version": [],
      "/blog/$slug": slugs.map((slug) => ({
        path: `/blog/${slug}/`,
        priority: 0.6,
        changeFrequency: "monthly" as const,
      })),
    },
  };
}
