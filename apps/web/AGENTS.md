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
| `--color-fg-secondary`   | `var(--grey-600)`           | Secondary text (`.text-color-secondary`)             |
| `--color-fg-muted`       | `var(--grey-500)`           | Muted text (`.text-color-muted`)                     |
| `--color-border`         | `var(--grey-500)`           | Default borders (`.border-color-brand`)              |
| `--color-border-subtle`  | `var(--grey-300)`           | Hairline/structural borders (`.border-color-subtle`) |
| `--color-border-bright`  | `oklch(0.5959 0.0333 78.6)` | Accent borders (`.border-color-bright`)              |
| `--color-brand-dark`     | `#57534e`                   | Checked states, emphasis (`bg-brand-dark`)           |
| `--brand-yellow`         | `oklch(0.9484 0.0672 90.6)` | Hero/footer warm wash (`.brand-yellow`)              |
| `--color-ink`            | `#0059ff`                   | Handwritten margin note ink (`text-ink`)             |

Note: there is no `--color-brand` token. Primary buttons use `bg-fg`.

### Shadow tokens

| Token                | Use for                                                                           |
| -------------------- | --------------------------------------------------------------------------------- |
| `--shadow-ring`      | 1px outline border effect (`.border-around`) — prefer over `border` when stacking |
| `--shadow-ring-left` | Left-edge only 1px outline                                                        |

### Typography

- **Body & UI text**: `font-sans` (Geist) — body copy, button labels, nav links
- **Headings**: `font-mono` (Geist Mono) — h1/h2, code, technical metadata (`--font-hand` aliases it)
- **Margin note**: `font-note` (Reenie Beanie) — the one handwritten line in the homepage hero
- Fonts are self-hosted from `src/fonts/` with their OFL texts; never load fonts from Google Fonts or another CDN
- Marketing pages render inside `SiteShell` (side nav, mobile bar, footer, paper wash). From `xl` up the side nav stays fixed in its left column for the whole page, so full-bleed sections span `main` (`w-[100cqw]`), not the viewport

### Buttons and controls

Use `buttonVariants` or `Button` from `@anlg/ui/components/ui/button` for every button and button-shaped link; it mirrors the desktop app's button. Fields, segmented switches, filter chips and text actions share the classes in `src/components/controls.ts`. Do not hand-write button classes, gradients or hover scales; see `BRAND.md`.

### Shape and motion

Single-line interactive controls (buttons, icon buttons, single-line inputs, selects, segmented controls, chips/badges, and single-line menu/nav rows) use pill or circle shapes (`rounded-full` with `corner-shape: round` from `corners.css`), while containers (cards, popovers, dialogs, textareas, code blocks, and multi-line rows) stay rounded rectangles. Transitions default to 220ms with `--ease-smooth`; use `duration-base` or `duration-slow` for longer ones. See `BRAND.md`.

## Component structure

Shared components live flat in `src/components/`; homepage sections live in `src/components/home-page/`.

For full brand reference, see `BRAND.md`.
