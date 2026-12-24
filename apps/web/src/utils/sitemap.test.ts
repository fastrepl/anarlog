import assert from "node:assert/strict";
import { Readable } from "node:stream";
import test from "node:test";
import { parseSitemap } from "sitemap";

import { getHreflangLinks } from "../lib/seo.ts";
import { getSitemap } from "./sitemap.ts";

test("sitemap preserves every HTML alternate on each hub but not untranslated articles", async () => {
  const xml = (await getSitemap(["example"])).toString();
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
