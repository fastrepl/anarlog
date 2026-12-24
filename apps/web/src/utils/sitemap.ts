import { existsSync, readdirSync } from "node:fs";
import { Readable } from "node:stream";
import { SitemapStream, streamToPromise } from "sitemap";

import type { FileRouteTypes } from "@/routeTree.gen";

import {
  getCanonicalUrl,
  getHreflangLinks,
  localeHubs,
  type LocaleHub,
} from "../lib/seo.ts";

export const publishedLocaleHubs = localeHubs.filter(({ path }) =>
  existsSync(`src/routes${path}index.tsx`),
);

const pages = [
  { path: "/about", priority: 0.8 },
  { path: "/blog/", priority: 0.8, changefreq: "weekly" },
  { path: "/guides/transcription/", priority: 0.8 },
  { path: "/changelog/", priority: 0.7, changefreq: "weekly" },
  { path: "/download/", priority: 0.9, changefreq: "weekly" },
  { path: "/enterprise/", priority: 0.8 },
  { path: "/eu/", priority: 0.8 },
  { path: "/security", priority: 0.8 },
  { path: "/pricing/", priority: 0.9 },
  { path: "/yc/", priority: 0.7 },
] satisfies {
  path: FileRouteTypes["fullPaths"];
  priority: number;
  changefreq?: string;
}[];

function getArticleSlugs() {
  return readdirSync("content/articles")
    .filter((file) => file.endsWith(".mdx"))
    .map((file) => file.replace(/\.mdx$/, ""));
}

export function getSitemap(
  articleSlugs = getArticleSlugs(),
  hubs: readonly LocaleHub[] = publishedLocaleHubs,
) {
  const entries = [
    ...hubs.map(({ path }) => ({
      url: getCanonicalUrl(path),
      priority: 1,
      changefreq: "monthly",
      links: getHreflangLinks(path, hubs).map(({ hrefLang, href }) => ({
        lang: hrefLang,
        url: href,
      })),
    })),
    ...pages.map(({ path, priority, changefreq }) => ({
      url: getCanonicalUrl(path),
      priority,
      changefreq: changefreq ?? "monthly",
    })),
    ...articleSlugs.map((slug) => ({
      url: getCanonicalUrl(`/blog/${encodeURIComponent(slug)}`),
      priority: 0.6,
      changefreq: "monthly",
    })),
  ];
  return streamToPromise(Readable.from(entries).pipe(new SitemapStream()));
}
