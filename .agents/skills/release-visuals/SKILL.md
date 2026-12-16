---
name: release-visuals
description: Capture shipped Anarlog desktop features for changelog pages, release posts and newsletter sections. Produce native GPUI screenshots, interaction GIFs, 16:9 social images and Loops markup without publishing.
metadata:
  internal: true
---

# Release visuals

Choose the mode from the request:

- **Changelog:** Read `packages/changelog/content/desktop/<version>.md` and both local AGENTS files. Pick 2-5 headline features from the summary and supporting bullets. Favor changes with a visible decision or result. Give each one a hero and a 1200x675 PNG for X and LinkedIn. Don't illustrate every bullet.
- **Newsletter:** Take the heading, paragraph and desktop version for each feature. Return one visual per headline, no caption. This is the screenshot alternative to the illustration workflow in `../product-update-newsletter/`.

Leave small fixes and invisible claims in text. Use straight ASCII quotes and apostrophes in alt text and documentation. Nothing in this skill authorizes uploading, deploying, sending email or posting.

1. **Verify the moment.** Read `packages/changelog/content/desktop/<version>.md`, inspect the implementation on `desktop_v<version>` and confirm the feature still exists on the latest published stable desktop tag. For a roundup, distinguish the introduction version from the build shown. Flag later corrections; don't turn a historical behavior into a current promise.
2. **Pick one thing to see.** Show the decision, result or layout, not every clause. Prefer a still. Animate only if the change tells a story the still cannot, e.g. typing a participant query. Show the payoff first for clients that stop at frame zero. Never animate a simulated performance comparison.
3. **Capture the real view.** Follow [README.md](README.md). Use the tagged desktop's `tests/screens.rs`, not HTML imitations or generated art. Start with its fixtures or make a minimal scene. Use temporary profiles, made-up meetings, `Example` contacts and reserved example domains. No personal data, real accounts, recordings, provider calls, analytics, keys, invented measurements or live updates. If a state can't be staged honestly, skip it and say why.
4. **Frame it.** Inspect raw PNGs before choosing a crop. Keep labels intact and focus on the relevant controls. Let a large window bleed off one edge if needed. Use the same rounded crop, soft two-layer shadow and related pastel colors across sections. Preserve text, icons and proportions. Only the background, mask, shadow, cursor and editorial timing are added. Never redraw or relabel controls.
5. **Inspect the export.** Review at page and mobile widths. Inspect every GIF over a loop, including frame zero. Check text, clipping, names, dates, stale results, cursor placement and banding. Use separate panels for a sequence and identify it as such in the PR. Do not imply simultaneous windows or fabricate a recording, sync result or future release.
6. **Hand off locally.** Return files, dimensions, byte counts, source evidence, staging limits and `sections.md`. Describe the useful state in alt text, not "screenshot of".

## Changelog handoff

Place each generated Markdown image between its section heading and the original bullets. Preserve frontmatter, credits, platform sections and claims. Run `node scripts/sync-desktop-changelogs.mjs` and `--check`, and commit both copies. Verify the tagged GPUI Markdown parser still presents the surrounding notes without raw URLs. Preview the actual desktop and mobile web layouts with the local heroes, and attach a screenshot to the PR. Review the social stills independently. Stage the assets for R2 as in the README. Do not merge a page with unavailable images or trigger a website deployment without authorization.

## Newsletter handoff

Aim for 1200x540 or 1200x720, PNG below 1 MB, GIF 4-9 seconds and under 2 MB. Keep PNG alternatives and reject files over 4,000,000 bytes. Check the 600 px contact sheet. The owner uploads one variant per heading and replaces its placeholder. Put the LMX between H3 and body, preserving the template's empty paragraph on each side.
