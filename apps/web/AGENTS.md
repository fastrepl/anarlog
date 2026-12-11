```bash
infisical export \
  --env=dev \
  --secret-overriding=false \
  --format=dotenv \
  --output-file="apps/web/.env" \
  --projectId=2c657781-c315-4082-b5e1-33ab5755cfcf \
  --path="/anarlog/web"
```

## Design System

All visual tokens live in `src/styles.css` inside the `@theme` block. Never use hardcoded hex values in components — always reference a token.

### Color tokens

The palette is built on an oklch grey scale. Key semantic tokens:

| Token                    | Value                       | Use for                                              |
| ------------------------ | --------------------------- | ---------------------------------------------------- |
| `--color-page`           | `#f2f1ef`                   | Page/canvas background (`bg-page`)                   |
| `--color-surface`        | `#ffffff`                   | Card, panel, modal backgrounds (`.surface`)          |
| `--color-surface-subtle` | `var(--grey-100)`           | Muted surface variants (`.surface-subtle`)           |
| `--color-fg`             | `var(--grey-900)`           | Primary text (`.text-color`)                         |
| `--color-fg-muted`       | `#57534e`                   | Secondary/body text (`.text-color-muted`)            |
| `--color-fg-subtle`      | `var(--color-border)`       | Placeholder, disabled, icons                         |
| `--color-border`         | `var(--grey-500)`           | Default borders (`.border-color-brand`)              |
| `--color-border-subtle`  | `var(--grey-300)`           | Hairline/structural borders (`.border-color-subtle`) |
| `--color-border-bright`  | `oklch(0.5959 0.0333 78.6)` | Accent borders (`.border-color-bright`)              |
| `--color-brand-dark`     | `#57534e`                   | Checked states, emphasis (`bg-brand-dark`)           |
| `--brand-yellow`         | `oklch(0.9484 0.0672 90.6)` | Hero/footer warm wash (`.brand-yellow`)              |
| `--color-ink`            | `#0059ff`                   | Handwritten margin note ink (`text-ink`)             |

Note: there is no `--color-brand` token. CTAs use `from-stone-600 to-stone-500`.

### Shadow tokens

| Token                | Use for                                                                           |
| -------------------- | --------------------------------------------------------------------------------- |
| `--shadow-ring`      | 1px outline border effect (`.border-around`) — prefer over `border` when stacking |
| `--shadow-ring-left` | Left-edge only 1px outline                                                        |

### Typography

- **Body & UI text**: `font-sans` (Geist) — body copy, labels, nav links
- **Headings & buttons**: `font-mono` (Geist Mono) — h1/h2, button labels, code, technical metadata (`--font-hand` aliases it)
- **Margin note**: `font-note` (Reenie Beanie) — the one handwritten line in the homepage hero
- Fonts are self-hosted from `src/fonts/` with their OFL texts; never load fonts from Google Fonts or another CDN
- Marketing pages render inside `SiteShell` (side nav, mobile bar, footer, paper wash). Mark the page's top section with `data-shell-hero`: the xl side nav stays visible while it is on screen, then hides until the pointer reaches the left edge or a nav link gets keyboard focus. Without a marker the nav stays visible
- **Editorial**: `font-serif` (Fraunces) — editorial emphasis, decorative moments
- **Italic accent**: `font-serif2` (Instrument Serif) — italic editorial accents

### CTA button pattern

Primary CTA uses Tailwind's stone gradient (not a custom token):

```tsx
"bg-linear-to-t from-stone-600 to-stone-500 text-white";
```

Secondary / ghost uses surface + border:

```tsx
"border border-neutral-200 bg-white text-neutral-700";
```

### Shape and motion

Single-line interactive controls (buttons, icon buttons, single-line inputs, selects, segmented controls, chips/badges, and single-line menu/nav rows) use pill or circle shapes (`rounded-full` with `corner-shape: round` from `corners.css`), while containers (cards, popovers, dialogs, textareas, code blocks, and multi-line rows) stay rounded rectangles. Transitions default to 70ms; use `duration-75` when a duration is needed, with no decorative easing or slow reveals. See `BRAND.md`.

## Component structure

Current folder layout:

```
src/components/
  admin/           # Internal admin tooling
  mdx/             # MDX renderer components
  notepad/         # Notepad feature demos
  sections/        # Page-level marketing sections
  transcription/   # Transcription feature demos
  *.tsx            # Flat root — layout, navigation, shared components
```

Most components currently live flat in the root. When touching a file, consider moving it to the appropriate subfolder.

For full brand reference, see `BRAND.md`.
