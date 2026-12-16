---
name: newsletter-images
description: Make newsletter section PNGs and optional looping GIFs from released Anarlog desktop UI. Use for feature screenshots, interaction mockups and local Loops image handoffs, not for campaign editing or sending.
metadata:
  internal: true
---

# Newsletter images

Start with a heading, the paragraph readers will see, and the desktop version. One visual per headline, no caption. Leave small-change lists and claims without a visible interface in text. This is the screenshot alternative to the illustration workflow in `../product-update-newsletter/`.

1. **Verify the moment.** Read `packages/changelog/content/desktop/<version>.md`, inspect the implementation on `desktop_v<version>` and confirm the feature still exists on the latest published stable desktop tag. For a roundup, distinguish the introduction version from the build shown. Flag later corrections; don't turn a historical behavior into a current promise.
2. **Pick one thing to see.** Show the decision, result or layout, not every clause. Prefer a still. Animate only if the change tells a story the still cannot, e.g. typing a participant query. Show the payoff first for clients that stop at frame zero. Never animate a simulated performance comparison.
3. **Capture the real view.** Follow [README.md](README.md). Use the tagged desktop's `tests/screens.rs`, not HTML imitations or generated art. Start with its fixtures or make a minimal scene. Use temporary profiles, made-up meetings, `Example` contacts and reserved example domains. No personal data, real accounts, recordings, provider calls, analytics, keys, invented measurements or live updates. If a state can't be staged honestly, skip it and say why.
4. **Frame it.** Inspect raw PNGs before choosing a crop. Keep labels intact and focus on the relevant controls. Let a large window bleed off one edge if needed. Use the same rounded crop, soft two-layer shadow and related pastel colors across sections. Preserve text, icons and proportions. Only the background, mask, shadow, cursor and editorial timing are added. Never redraw or relabel controls.
5. **Inspect the export.** Review `preview.png` at 600 px and mobile width. Inspect the first, middle and last frames of each GIF and watch a complete loop. Check text, clipping, stale results, names, dates, invented states, cursor position and gradient banding. Aim for 1200×540 or 1200×720, PNG below 1 MB, GIF 4–9 seconds and under 2 MB. Reject files over 4,000,000 bytes. Keep the PNG fallback even for animations.
6. **Hand off locally.** Return the files, dimensions, byte counts, version/source evidence, staging limitations and `sections.md`. Use straight quotes and apostrophes in alt text. Describe the useful state, not "screenshot of". The owner uploads **one** variant per heading and replaces its placeholder with the hosted URL. The LMX goes between H3 and body, keeping the template's empty paragraph on each side. Never upload or edit a campaign as part of this skill.
