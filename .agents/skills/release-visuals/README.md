# Release visuals

Example instructions for a new thread:

- `Use $release-visuals in changelog mode for desktop 2.0.17. Illustrate the headline features, update both Markdown copies, preview the page and prepare X and LinkedIn stills. Do not publish.`
- `Use $release-visuals in newsletter mode for desktop 2.0.15 with the attached headings and paragraphs. Return the images, GIF alternatives and Loops snippets. Do not upload or send.`

Run from the repository root. Use a Linux desktop build environment with the repo Rust toolchain and native dependencies, Vulkan (Mesa `mesa-vulkan-drivers` works headlessly), Git, Python 3 and `uv`. No account, display, microphone or Loops credentials needed. The first Rust build can take several minutes and many GB.

```sh
skill=.agents/skills/release-visuals
job=$(mktemp -d)
version=2.0.17
git fetch origin tag "desktop_v$version"
export CARGO_TARGET_DIR="$PWD/apps/desktop-gpui/target"
scene="$skill/desktop-$version"
notes="packages/changelog/content/desktop/$version.md"
python3 "$skill/capture.py" "$version" "$scene/scene.rs" "$job/raw"
uv run --with pillow==13.0.0 --with numpy==2.5.5 python "$skill/render.py" \
  "$scene/cards.json" "$job/raw" "$job/out" --changelog "$notes"
```

For newsletter mode use `version=2.0.15`, `scene="$skill/pilot"` and omit `--changelog "$notes"`. This retains the original `render.py RECIPE RAW OUT` interface. For a new release follow [SKILL.md](SKILL.md), copy the nearest scene and recipe plus any fixture SQL to scratch, and adapt the steps and paths. Use trusted inputs: the scene runs as Rust and the SQL seeds the temporary library.

### Changelog and social

Set `anchor` in each card to a unique passage from the notes. The renderer checks it occurs once and uses the notes filename for the asset URL. Place the headings and image lines in `out/sections.md` before the corresponding bullets. Run `node scripts/sync-desktop-changelogs.mjs` and `node scripts/sync-desktop-changelogs.mjs --check`. Keep only the chosen heroes and the `social/` PNGs. A `social` object can override the crop, position or panel layout for the 16:9 still.

With the web dev server on port 3000 and Chromium installed, run:

```sh
uv run --with playwright python "$skill/preview.py" "$notes" "$job/out/heroes" "$job/preview"
```

The browser serves staged bytes only for this release's static asset requests and checks the real page's decoded images and alt text at 1440 and 390 px. It does not prove publication. For an approved publication, the asset owner must use `publishObject` from `apps/web/scripts/r2-assets.mjs` for each `heroes/` file with path `changelog/desktop/<version>/<hashed-filename>` and the correct MIME type. This writes under `anarlog/` in `fastrepl-static-assets` and verifies `https://static.anarlog.so/` bytes and MIME. Never overwrite an existing key. Verify the public URLs before merging: changes under `packages/` on main trigger `web_ci` and `web_cd`. Social files are local handoffs only.

### Capture and framing

The newsletter pilot renders 2.0.15 receiving the 2.0.17 update. Before showing an update version, verify the latest published stable desktop release and change both `show_ready_update` and its alt text. The recording panels combine separate native header captures, not a timed recording. The attachment scene queues two local imports through the automatic backup service; the mock account never transfers them.

- `capture.py` adds a temporary test target in a disposable tagged worktree. It reuses the release's headless startup, then runs your scene instead of the default library seed. Use `open`, `click`, `write` and `capture` from that tag's `apps/desktop-gpui/tests/screens.rs`. Recheck routes, shortcuts, coordinates and the seed hook when changing releases. Dates are relative to the capture day.
- Inspect `$job/raw`. Each JSON entry names an output, heading, alt text, `still` (raw filename without `.png`), `crop` in source pixels `[left, top, width, height]`, scaled `width`, canvas `height` and three colors (base, highlight, shade). Centered by default; `left`, `top` and `radius` are optional output pixels.
- To show two moments together, `panels` maps a frame name to a list of `[raw name, placement]` pairs. Each placement overrides the section's crop or position for that panel. Use separate cards so the composition can't be mistaken for a single app window.
- Optional `beats` are `[raw name, hold milliseconds, cursor x, cursor y]` in output pixels. Start with the still. Budget another 360 ms for each cursor move, including across the loop boundary. A `null` name is the bare background, with a 160 ms fade on either side instead. Use real captures of each state. Rerun just the last command to adjust the framing or pacing.
- Check the contact sheet and hand off the individual images with `sections.md`. Newsletter `LOOPS_URL_FOR_...` values are placeholders, not hosted images.
