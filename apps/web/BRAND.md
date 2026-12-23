# Anarlog Brand

This document is the single source of truth for Anarlog's visual identity on the web. All tokens referenced here are defined in `src/styles.css` and available as Tailwind utilities.

---

## Review

Overall feeling from the marketing websites should be like from carefully crafted notebook that lives in the digital space: lines and grids from the notebook with handwritten patterns or dropped graphic on it (like cut from other sources) stays near the mono fonts, structured outputs and interfaces.
Anarlog is a brand that values place for thoughts and slow pace of exploration. It transforms into layouts with a lot of air in them and free spaces. Less distracting colors and small elements.

## Color

The palette is warm neutral — built on an oklch grey scale with off-white and stone tones. The one moment of warmth is the brand yellow used for hero gradients and the footer. Primary CTAs use a stone gradient. Everything else recedes.

### Grey scale (foundation)

These oklch values power most semantic tokens through `var()` references.

| Token        | Value                         |
| ------------ | ----------------------------- |
| `--grey-900` | `oklch(0.3 0.0197 81.53)`     |
| `--grey-700` | `oklch(0.4922 0.0127 67.79)`  |
| `--grey-600` | `oklch(0.6182 0.0018 67.8)`   |
| `--grey-500` | `oklch(0.7782 0.0018 67.8)`   |
| `--grey-300` | `oklch(0.9213 0.0027 106.45)` |
| `--grey-100` | `oklch(0.9558 0.0045 78.3)`   |

### Semantic palette

| Role            | Token                    | Value                         | Tailwind / utility class                     |
| --------------- | ------------------------ | ----------------------------- | -------------------------------------------- |
| Page background | `--color-page`           | `#f2f1ef`                     | `bg-page`                                    |
| Surface         | `--color-surface`        | `#ffffff`                     | `bg-surface`, `.surface`                     |
| Surface muted   | `--color-surface-subtle` | `var(--grey-100)`             | `bg-surface-subtle`, `.surface-subtle`       |
| Primary text    | `--color-fg`             | `var(--grey-900)`             | `text-fg`, `.text-color`                     |
| Secondary text  | `--color-fg-secondary`   | `var(--grey-600)`             | `text-fg-secondary`, `.text-color-secondary` |
| Muted text      | `--color-fg-muted`       | `var(--grey-500)`             | `text-fg-muted`, `.text-color-muted`         |
| Default border  | `--color-border`         | `var(--grey-500)`             | `.border-color-brand`, `.divide-brand`       |
| Hairline border | `--color-border-subtle`  | `var(--grey-300)`             | `.border-color-subtle`                       |
| Accent border   | `--color-border-bright`  | `oklch(0.5959 0.0333 78.6)`   | `.border-color-bright`                       |
| Active border   | `--color-border-active`  | `oklch(0.9213 0.0027 106.45)` | —                                            |
| Brand dark      | `--color-brand-dark`     | `#57534e`                     | `bg-brand-dark`                              |
| Brand yellow    | `--brand-yellow`         | `oklch(0.9484 0.0672 90.6)`   | `.brand-yellow`                              |
| Ink             | `--color-ink`            | `#0059ff`                     | `text-ink`                                   |

### Usage rules

- Never introduce a color outside this palette without updating the token set first.
- `brand-dark` is used for checked states, emphasis and focus outlines. Primary CTAs use `from-stone-600 to-stone-500` (Tailwind's stone scale), not a custom token gradient.
- `brand-yellow` is the warm wash at the top of marketing pages and the footer gradient. It is **not** used for buttons or text.
- `ink` is only for the handwritten margin note in the homepage hero.
- Tailwind's `neutral-*` and `stone-*` scales appear in components as fallback, but semantic tokens above take precedence for brand-facing UI.
- Shared components in `packages/ui` use these same tokens. Names such as `bg-popover`, `bg-accent` and `bg-primary` are not defined on the web and render nothing.

---

## Typography

Three typefaces are self-hosted from `src/fonts/`, each next to its OFL license; no font is fetched from a third-party CDN.

| Face | Font          | Variable      | Role                                                       |
| ---- | ------------- | ------------- | ---------------------------------------------------------- |
| Sans | Geist         | `--font-sans` | Body copy, button labels, navigation                       |
| Mono | Geist Mono    | `--font-mono` | Headings (h1/h2), small uppercase labels                   |
| Note | Reenie Beanie | `--font-note` | The handwritten margin note in the homepage hero, one line |

`--font-hand` aliases `--font-mono` for headings that use the `font-hand` class. Redaction and the Noto catalog in `public/fonts/` are only used to render OG images on the server.

### Base layer rules (from `styles.css`)

- `html, body` → `font-sans` on `--color-page`; marketing pages add the `--brand-yellow` wash from `SiteShell`
- `h1, h2` → `font-mono`, weight 500, tracking -0.02em, line-height 1.3; spans inside them inherit
- `h3–h6, p, span, li` → `font-sans`
- `p` → `font-size: 1.3rem`, `line-height: 1.5`
- `button, [role="button"]` → `font-sans`

### Type scale principles

- **Heading hierarchy**: h1/h2 use `font-mono` by default (per base styles); section headings use `tracking-wide`.
- **Weight contrast**: Pair heavy display weight (`font-semibold` / `font-bold`) with light body weight (`font-normal`). Never use two heavy weights adjacently.
- **Letter spacing**: Tight (`tracking-tight`) on large display type. Open (`tracking-wider`) on all-caps labels and category tags.
- **Minimum readable size**: 14px for body, 12px only for all-caps labels or metadata.

---

## Borders & Shadows

| Token                | Value                              | Class            | Use                        |
| -------------------- | ---------------------------------- | ---------------- | -------------------------- |
| `--shadow-ring`      | `0 0 0 1px var(--color-border)`    | `.border-around` | Default card/panel outline |
| `--shadow-ring-left` | `-1px 0 0 1px var(--color-border)` | —                | Left-edge only outline     |

**Prefer `shadow-ring` over CSS `border`** when an element already has box-shadow — avoids double-border stacking issues.

Shape and motion:

- Interactive controls and single-line rows (buttons, icon buttons, inputs, selects, segmented tabs, chips/badges, avatars, and single-line menu/nav rows) use pill or circle shapes (`rounded-full`, paired with `corner-shape: round` in `packages/ui/src/styles/corners.css`). Multi-line containers (cards, popovers, dialogs, textareas, code blocks, and callouts) stay rounded rectangles.
- Motion is short and eased. Transitions default to 220ms with `--ease-smooth`; see [Motion](#motion). Continuous illustration loops (marquees, audio bars, spinners) keep their timing.

---

## Layout

Marketing pages render inside `SiteShell`: a fixed side nav on large screens, the page content, and the footer.

### Breakpoints

| Name            | Value              | Purpose                       |
| --------------- | ------------------ | ----------------------------- |
| `laptop`        | `72rem` (1152px)   | General responsive breakpoint |
| `wide`          | `87.5rem` (1400px) | Wide side nav sizing          |
| `xl` (Tailwind) | `1280px`           | Side nav replaces the top bar |
| `md` (Tailwind) | `768px`            | Top bar shows inline links    |

### Key dimensions

| Purpose                  | Value                                |
| ------------------------ | ------------------------------------ |
| Outer max-width          | `max-w-[1800px]` (nav and content)   |
| Top bar max-width        | `max-w-6xl`                          |
| Top bar height           | `h-14` (56px)                        |
| Scroll margin (anchors)  | `69px`                               |
| Section vertical padding | `py-12` (mobile) / `py-16` (desktop) |
| Card internal padding    | `p-4` (compact) / `p-8` (feature)    |

### Responsive layout tiers

| Range                  | Layout                                          |
| ---------------------- | ----------------------------------------------- |
| `< md` (< 768px)       | Fixed top bar with a menu button, single column |
| `md – xl` (768–1280px) | Fixed top bar with inline links, single column  |
| `xl+` (1280px+)        | Fixed side nav and content                      |

---

## Brand yellow & noise

Marketing pages (homepage, product pages, etc.) have a warm yellow gradient wash at the top, rendered as two overlapping layers:

1. A CSS gradient from `var(--brand-yellow)` to `transparent` covering `h-[180vh]`.
2. A repeating noise texture at 30% opacity with a mask that fades it out downward. Both layers live in `PaperWash` in `src/components/site-shell.tsx`.

Resource pages (docs, blog, gallery, changelog, etc.) skip this background.

The footer mirrors the effect in reverse: a gradient from `transparent` to `var(--brand-yellow)` with the same noise texture.

---

## Background patterns

Utility classes for decorative backgrounds applied to sections and cards:

| Class                     | Pattern                                 |
| ------------------------- | --------------------------------------- |
| `.bg-lined-notebook`      | Horizontal lines (subtle border color)  |
| `.bg-lined-notebook-dark` | Horizontal lines (default border color) |
| `.bg-dotted`              | Dot grid (subtle)                       |
| `.bg-dotted-dark`         | Dot grid (default)                      |
| `.bg-grid`                | Full grid (subtle)                      |
| `.bg-grid-dark`           | Full grid (default)                     |

All patterns use 24px spacing (23px gap + 1px line) and reference border color tokens.

---

## Components

### Buttons

Every button and button-shaped link comes from `buttonVariants` (or `Button`) in `packages/ui/src/components/ui/button.tsx`. It is the web counterpart of the desktop app's `Button` in `apps/desktop/src/ui/components/button.rs`: a flat pill with a medium-weight sans label, a 16px regular-weight icon and no gradient. Do not hand-write button classes.

```tsx
<Link className={buttonVariants({ size: "hero" })} to="/download/">
  Download for free
</Link>;
```

| Variant               | Desktop variant | Use                                               |
| --------------------- | --------------- | ------------------------------------------------- |
| `default`             | Primary         | The one main action in a section, form or dialog  |
| `outline`             | Outline         | An alternative beside a primary, or a card action |
| `secondary`           |                 | A quiet filled action on a white card             |
| `ghost`               | Ghost           | Icon buttons and toolbar actions                  |
| `destructive`         |                 | Confirming a deletion or disconnect               |
| `destructive-outline` |                 | Opening a destructive confirmation                |

| Size      | Height               | Use                                      |
| --------- | -------------------- | ---------------------------------------- |
| `sm`      | 28px, as on desktop  | Dense toolbars and inline actions        |
| `default` | 36px                 | Account, dialogs, shared notes, top bar  |
| `lg`      | 44px                 | Forms and page sections                  |
| `hero`    | 48px, 56px from `sm` | Homepage calls to action                 |

`icon` (36px) and `icon-sm` (28px) are the circular sizes. Gold is the desktop app's recording color; do not use it for web actions.

### Fields, tabs and text actions

`src/components/controls.ts` holds the shared classes for the other controls: `fieldClassName` for single-line inputs, `segmentedGroupClassName` and `segmentedItemClassName` for two-way switches, `chipClassName` for filters, and `textActionClassName` for quiet actions such as "Back". Links inside prose and navigation stay links.

### Nav link

Text-only, dotted underline on hover.

```tsx
<a className="text-fg-muted hover:text-fg text-sm decoration-dotted transition-colors hover:underline">
  Link
</a>;
```

The standard hover class used across navigation is:

```tsx
const linkHover =
  "hover:underline hover:decoration-dotted hover:underline-offset-4";
```

### Section label (category tag)

All-caps mono, wide tracking, muted.

```tsx
<span className="text-fg-secondary font-mono text-xs font-semibold tracking-wider uppercase">
  Features
</span>;
```

### Card

No heavy shadow. Border ring or hairline border, surface background.

```tsx
<div className="border-border bg-surface border p-4">…</div>;
```

Or with `shadow-ring`:

```tsx
<div className="border-around bg-surface p-4">…</div>;
```

### Hero container

The homepage hero uses a dark-bordered container that fills most of the viewport:

```tsx
<div className="border-fg min-h-[80vh] rounded-lg border">…</div>;
```

---

## Logo

Use the official Anarlog wordmark SVG for website and public-facing artifacts.
Do not re-render the wordmark as text in any font or alter its letterforms.

- The website serves the black wordmark from `public/logo.svg` through the
  `AnarlogLogo` component.
- Public documentation uses `docs/logo/light.svg` on light backgrounds and
  the white `docs/logo/dark.svg` variant on dark backgrounds.
- Preserve the wordmark's aspect ratio and provide the accessible name
  "Anarlog" when it is rendered as meaningful content.

---

## Motion

- **Default UI transitions**: transitions default to `220ms` (`--transition-duration-fast`) with `--ease-smooth`, set through `--default-transition-duration` and `--default-transition-timing-function` in `src/styles.css`.
- **Longer transitions**: use `duration-base` (`300ms`) for larger movements and `duration-slow` (`480ms`) for reveals.
- **Button feedback**: buttons change fill on hover and move down 1px while pressed, as in the desktop app. They do not scale.
- Respect `prefers-reduced-motion` for reveals and loops.
- No bounce, no spring, and no decorative UI keyframes; continuous illustration loops (such as marquees, audio bars, and spinners) keep their loop timing.

### Animation utility classes

| Class                   | Description                                   |
| ----------------------- | --------------------------------------------- |
| `.animate-shake`        | Horizontal shake (validation feedback, 0.5s)  |
| `.animate-scroll-left`  | Infinite horizontal scroll left (logo clouds) |
| `.animate-scroll-right` | Infinite horizontal scroll right              |
| `.animate-fade-in-out`  | 3s fade in/out loop (decorative)              |
| `.animate-dot-wave`     | 3s opacity wave (loading indicators)          |

---

## Component folder structure

Shared components live flat in `src/components/`; homepage sections live in `src/components/home-page/`. Components used by more than one package live in `packages/ui`.
