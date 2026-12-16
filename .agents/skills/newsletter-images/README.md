# Newsletter section images

Run from the repository root. Use a Linux desktop build environment with the repo Rust toolchain and native dependencies, Vulkan (Mesa `mesa-vulkan-drivers` works headlessly), Git, Python 3 and `uv`. No account, display, microphone or Loops credentials needed. The first Rust build can take several minutes and many GB.

```sh
skill=.agents/skills/newsletter-images
job=$(mktemp -d)
version=2.0.15
git fetch origin tag "desktop_v$version"
export CARGO_TARGET_DIR="$PWD/apps/desktop-gpui/target"
python3 "$skill/capture.py" "$version" "$skill/pilot/scene.rs" "$job/raw"
uv run --with pillow==13.0.0 --with numpy==2.5.5 python "$skill/render.py" \
  "$skill/pilot/cards.json" "$job/raw" "$job/out"
```

For a new section, give the agent the heading, feature description and release. Follow [SKILL.md](SKILL.md) to verify the claim. Copy `pilot/scene.rs`, `sample.sql` and `cards.json` to a scratch directory, keep only the relevant steps and substitute your version and paths above. These are trusted local inputs: the scene runs as Rust and the SQL seeds the temporary library.

The pilot renders 2.0.15 receiving the 2.0.17 update. Before making a new update visual, verify the latest published stable desktop release and change both `show_ready_update` and its alt text. The recording panels combine separate native header captures, not a timed recording. The attachment scene queues two local imports through the automatic backup service; the mock account never transfers them.

- `capture.py` adds a temporary test target in a disposable tagged worktree. It reuses the release's headless startup, then runs your scene instead of the default library seed. Use `open`, `click`, `write` and `capture` from that tag's `apps/desktop-gpui/tests/screens.rs`. Recheck routes, shortcuts, coordinates and the seed hook when changing releases. Dates are relative to the capture day.
- Inspect `$job/raw`. Each JSON entry names an output, heading, alt text, `still` (raw filename without `.png`), `crop` in source pixels `[left, top, width, height]`, scaled `width`, canvas `height` and three colors (base, highlight, shade). Centered by default; `left`, `top` and `radius` are optional output pixels.
- To show two moments together, `panels` maps a frame name to a list of `[raw name, placement]` pairs. Each placement overrides the section's crop or position for that panel. Use separate cards so the composition can't be mistaken for a single app window.
- Optional `beats` are `[raw name, hold milliseconds, cursor x, cursor y]` in output pixels. Start with the still. Budget another 360 ms for each cursor move, including across the loop boundary. A `null` name is the bare background, with a 160 ms fade on either side instead. Use real captures of each state. Rerun just the last command to adjust the framing or pacing.
- Check the email-width contact sheet and hand off the individual images with `sections.md`. The `LOOPS_URL_FOR_…` values are placeholders, not hosted images.
