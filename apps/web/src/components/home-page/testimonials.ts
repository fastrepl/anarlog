import { assetUrl } from "../../lib/asset-url.ts";

const hyprnoteContext = "Hyprnote is Anarlog's former name.";
const charContext =
  "About Char, Anarlog's name then. Char is now a separate product.";

export const testimonials = [
  {
    excerpt: "Hyprnote is great and fully local. But use them with consent.",
    context: hyprnoteContext,
    author: "Tobi Lutke",
    username: "tobi",
    postedAt: "2025-10-30T13:42:28Z",
    avatar: assetUrl("anarlog/blog/testimonials/tobi.jpg"),
    url: "https://x.com/tobi/status/1983892259230699921",
  },
  {
    excerpt: "…Hyprnote is worth a look",
    context: hyprnoteContext,
    author: "Anand Chowdhary",
    username: "AnandChowdhary",
    postedAt: "2025-12-08T10:44:01Z",
    avatar: assetUrl("anarlog/blog/testimonials/anand.jpg"),
    url: "https://x.com/AnandChowdhary/status/1997980479698723119",
  },
  {
    excerpt:
      "…it's the best open source one that respects privacy & isn't a walled garden like others",
    context: charContext,
    author: "James Koshigoe",
    username: "JamesKoshigoe",
    postedAt: "2026-02-20T02:45:13Z",
    avatar: assetUrl("anarlog/blog/testimonials/james-k.jpg"),
    url: "https://x.com/JamesKoshigoe/status/2024676687980671195",
  },
  {
    excerpt: "Open access to my data…",
    context: charContext,
    author: "James LePage",
    username: "jameswlepage",
    postedAt: "2026-04-11T01:44:47Z",
    avatar: assetUrl("anarlog/blog/testimonials/james-l.jpg"),
    url: "https://x.com/jameswlepage/status/2042780872693166169",
  },
];

export const testimonialExcerptWidths = { wide: 340, narrow: 240 };

export function testimonialExcerptSrc(
  username: string,
  width: keyof typeof testimonialExcerptWidths,
) {
  return `/images/testimonials/${username}-${width}.svg`;
}
