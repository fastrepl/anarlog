import assert from "node:assert/strict";
import { Readable } from "node:stream";
import test from "node:test";
import { parseSitemap } from "sitemap";

import { getHreflangLinks, localeHubs } from "../lib/seo.ts";
import { getSitemap } from "./sitemap.ts";

test("sitemap preserves every HTML alternate on each hub but not untranslated articles", async () => {
  const xml = (await getSitemap(["example"], localeHubs)).toString();
  assert.match(xml, /xmlns:xhtml="http:\/\/www.w3.org\/1999\/xhtml"/);
  const entries = await parseSitemap(Readable.from([xml]));
  const links = getHreflangLinks("/").map(({ href, hrefLang }) => ({
    lang: hrefLang,
    url: href,
  }));
  for (const { url, lang } of links) {
    if (lang === "x-default") continue;
    assert.deepEqual(entries.find((entry) => entry.url === url)?.links, links);
  }
  const article = entries.find((entry) => entry.url.endsWith("/blog/example/"));
  assert.deepEqual(article?.links, []);
});

test("an English-only build does not advertise unshipped locale hubs", async () => {
  const hubs = [localeHubs[0]];
  const xml = await getSitemap([], hubs);
  const entries = await parseSitemap(Readable.from([xml]));
  assert.deepEqual(getHreflangLinks("/", hubs), []);
  assert.ok(entries.some((entry) => entry.url === "https://anarlog.so/"));
  assert.ok(entries.every((entry) => entry.links.length === 0));
  for (const { path } of localeHubs.slice(1)) {
    assert.ok(!entries.some((entry) => new URL(entry.url).pathname === path));
  }
});
