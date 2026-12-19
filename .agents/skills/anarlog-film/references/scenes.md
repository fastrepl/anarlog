# Scene recipes

Each scene is one `.layer` with a `.copy` (tag, headline, optional footnote) and a `.demo` holding an 880px-wide `.dz` box, plus a `renderSx(t)` that takes scene time. The template already holds the CSS and helpers named here: `P`, `E.snap`, `win`, `show`, `move`, `wipe`, `typed`, `draw`, `noise`, `along`, `pointsOf`, `renderCopy`, `clock`, and the components `.node`, `.panel`, `.row`, `.stamp`, `.tag`, `.hl`, `.wave`, `.tbl`, `.boundary`, `.route`, `.group-label`, `.code-line`, `.repo`.

Skeleton:

```html
<div class="layer" id="s4">
  <div class="abs copy">
    <span class="tag hot"><span class="dot"></span>Anarlog · on device</span>
    <h2><span>No bot.</span> <span>Just your machine.</span></h2>
    <div class="note">Mic + system audio · captured locally</div>
  </div>
  <div class="abs demo"><div class="dz"><!-- the demo --></div></div>
</div>
```

```js
const s4 = $("s4");
function renderS4(t) {
  show(s4, win(t, 20.0, 28.3)); // on screen 20.0-28.3, hard 0.18s cuts
  renderCopy(s4, t, 20.0); // tag, headline, footnote wipe in from +0.25s
  const p = P(t, 20.4, 0.3);
  show($("s4Cap"), p > 0 ? 1 : 0);
  wipe($("s4Cap"), p); // hairline wipe, left to right
}
// and call renderS4(t) from render()
```

`.tag.hot` takes the zone accent: crimson in the red zone, emerald in the local zone. Use one per scene.

## Opening line

A centred bold line types out on the obsidian grid after the wordmark docks (template `S1`). Keep it under ~45 characters; it may wrap to two lines at 104px. The untyped remainder is rendered invisibly so the line never reflows; keep that pattern when you change it.

## Forensic egress map (red zone)

The template's `S2`. A call node whose last participant tile flips to `BOT ●`, an orthogonal wire to a `VENDOR CLOUD · US` node, then a bus fanning out to four `SUB-PROC 0N` nodes. Crimson packets ride every wire.

- Wires are `<polyline class="wire hot" points="x,y x,y ..." pathLength="1">` inside an SVG the size of `.dz`. Draw them with `draw(wire, P(t, at, 0.4))`.
- Packets are 12px squares placed with `along(pointsOf(wire), u)` where `u = ((t - start) * speed + k / n) % 1`: constant speed, evenly spaced, deterministic.
- Keep nodes at least 24px apart and wires on whole-pixel coordinates that hit node centres.
- The egress counter in the top rail starts with the first packet (`EGRESS_FROM`).
- Label the scene `ILLUSTRATIVE: TYPICAL CLOUD NOTETAKER` in the footnote. Never draw a real product's UI or logo.

## Custody record (red zone)

A `.panel` of `.row`s (key in mono uppercase, value typed with `typed(text, t, at, 44)`), each value landing on the phrase that says it. While a row is typing, give it `background: var(--crimson-wash)`. End with a `.stamp` (3px crimson border, mono, `OUT OF YOUR CUSTODY`) that cuts in with a 1.12 → 1 scale over 0.14s, straddling the panel's bottom edge.

```html
<div class="panel" id="s3Panel">
  <div class="panel-head"><span>CUSTODY RECORD</span><span>meeting_2026-11-26.m4a</span></div>
  <div class="row"><span class="k">Jurisdiction</span><span class="v hot"></span></div>
</div>
<div class="stamp" id="s3Stamp" style="right: 28px; bottom: -36px">OUT OF YOUR CUSTODY</div>
```

## Polarity cut

`CUT = { at, dur }` in the timing block. `renderBackdrop` grows `#wipe` (newsprint, 2px emerald leading edge) across the stage, then sets `stage.dataset.zone = "local"` and every token flips. The last red scene stays visible until the wipe has covered it (`win(t, a, CUT.at + CUT.dur, 0.18, 0.01)`); the first local scene cuts in as it lands. One cut per film.

## Zero-bot capture timeline (local zone)

The template's `S3` top panel: a `.panel-head` with a blinking `● REC hh:mm:ss` clock (from `clock(base + t - a)`) and `BOTS IN CALL: 0` in emerald, then two `.wave-row`s (`MIC`, `SYSTEM AUDIO`) of 44 bars each. Bar heights come from `noise(i, t)` times a slow envelope per row, so the two sources move independently and every render matches.

## Local SQLite inspector (local zone)

The template's `S3` lower panel: the real path in the head, then a `.tbl` with `SESSIONS / LENGTH / STORED` and three rows whose `STORED` column reads `LOCAL` in emerald. The current meeting's row title gets the yellow `.hl` sweep (`--hl` from 0 to 100%) and its length ticks with the REC clock. Close the scene with the `.boundary`: a 2px emerald frame around both panels with a `DEVICE BOUNDARY · NET EGRESS 0 B` tab.

Use the real paths: macOS `~/Library/Application Support/anarlog/app.db`, Windows `%APPDATA%\anarlog\app.db`, Linux `~/.local/share/anarlog/app.db`. Show table names only if they match `crates/db-app` (`sessions` does).

## BYOK / EU gateway router (local zone)

An input node (`Audio + transcript`) on the left, a vertical trunk at x≈290, and two groups of `.route` rows on the right under `.group-label`s: `ON THIS DEVICE` (Parakeet, Whisper, Ollama) and `YOUR OWN ENDPOINT` (Mistral EU, Azure OpenAI EU region, LiteLLM / Bifrost gateway).

```js
// [scene time, route index]: the active route follows the words that name it.
const PICKS = [[29.5, 0], [30.3, 1], [31.2, 2], [32.6, 3]];
const pick = PICKS.filter(([at]) => t >= at).pop();
routes.forEach((r, i) => r.classList.toggle("on", pick?.[1] === i));
wires.forEach((w, i) => w.setAttribute("class", pick?.[1] === i ? "wire ok" : "wire"));
```

The active row also gets a yellow sweep behind its label. Only list providers the settings UI actually offers (`apps/desktop-gpui/src/product/providers.rs`).

## managed_settings.json policy lock (local zone)

A `.panel` headed `managed_settings.json` / `MDM · SCHEMA 1`, with `.code-line`s (line number, source, lock cell). Type the JSON fast (90 chars/s) so it is complete before the voice says "lock"; then, key by key on the word, a `LOCKED` badge wipes in and a yellow sweep runs under the line. Close with the `.repo` bar (`github.com/fastrepl/anarlog` + `MIT`).

Only use keys `crates/db-app/src/managed_settings.rs` accepts, with their allowed values: `cloud_sync_enabled: false`, `telemetry_consent: false`, `crash_reporting_consent: false`, `automatic_updates: false`, `intelligence_disabled: true`, `save_recordings`, `auto_start_scheduled_meetings`, `audio_retention: "forever"`, `current_stt_provider: "custom"` with `ai_provider:stt:custom` (`{ "type": "stt", "base_url": "https://...", "api_key": "" }`). The policy file never contains an API key: `api_key` is always `""`.

## Polarity split-screen

For a direct comparison in one frame: two `.layer`s clipped to halves, each forced to its own zone.

```html
<div class="layer" id="s5Red" data-zone="red" style="clip-path: inset(0 50% 0 0); background: var(--obsidian)"></div>
<div class="layer" id="s5Local" data-zone="local" style="clip-path: inset(0 0 0 50%); background: var(--page)"></div>
```

The zone rules match any element with `data-zone`, so each half carries its own tokens while the stage stays in one zone. Put a 2px divider at x=960 in `--line-strong`, one mono header per half (`THIRD-PARTY CLOUD` / `ANARLOG`), and mirror the same rows on both sides (`AUDIO`, `TRANSCRIPT`, `RETENTION`, `JURISDICTION`) so the eye compares line by line. No headline column in this scene: put a single centred headline above both halves. In 9:16, stack the halves top and bottom instead.

## Product exhibits (local zone)

When a beat shows Anarlog at work (a memo, the chat, dictation, the Dock or the menu bar), draw the real desktop UI from the GPUI code as an **exhibit**: evidence pinned into the dossier, not a restyled mockup.

- **Frame.** Put each exhibit in a square `.panel` whose `.panel-head` names the surface and its source, such as `EXHIBIT · CHAT COMPOSER` / `apps/desktop-gpui/src/chat/view.rs`. The frame and everything around it keep the film's square geometry.
- **Inside the frame, the app wins.** Keep the app's own radii, colours, copy and icons, so the exhibit matches what a viewer sees after installing Anarlog. This is the only place rounded shapes appear. Leave out shadows, blur and vibrancy: a floating surface keeps only its hairline border.
- **Scale.** The sizes below are the app's logical pixels from the code; draw them at 2x. Fit the exhibit inside the 880px `.dz` by cropping to the part the line talks about, not by shrinking it.
- **Copy** is the English source string of the view's `i18n::t("...")` call (its msgid in `apps/desktop-gpui/locales/en/messages.po`), character for character, including `…` versus `...`.
- **Colours** come from the light theme in `packages/design-system/src/tokens.css`: background `hsl(60 9% 98%)`, card `#fff`, foreground `hsl(24 10% 10%)`, border `hsl(24 6% 90%)`, muted `hsl(60 5% 96%)`, muted foreground `hsl(25 5% 45%)`, primary `hsl(24 10% 16%)`. Type is `system-ui`.
- **Icons** are the SVGs the view loads (`apps/desktop-gpui/src/chat/icons/`, `src/editor/icons/`, `src/meeting/icons/`), inlined with `currentColor` so `film.html` stays self-contained.
- **A whole window** gets macOS traffic lights (`#ff5f57`, `#febc2e`, `#28c840`) in its title bar and nothing the app does not draw itself.
- Never draw Anarlog UI in the red zone, and never draw another product's UI.

### Note page

A note is `NoteView` (`apps/desktop-gpui/src/workspace/open_note.rs`) over the editor in `src/editor/`. Pin the exhibit's `top`, because the memo grows.

- **Header row.** It leads with the view switcher, the breadcrumb, or neither, never both. With more than one tab it shows the switcher. With one tab it shows the breadcrumb (folder chip, `/`, the title, `Untitled` when empty, at most 224px wide) only on a note that is not recording and has not been recorded: no transcript, no audio and no ended event. Any other one-tab note shows neither. Without the breadcrumb, the folder chip sits at the right of the header. The switcher is a 28px pill with 2px padding and the foreground at 10% behind it, showing only when there is more than one tab: one tab per summary (labelled with the template's title, else the summary's stored title unless it is empty, `Summary`, an ID or a timestamp, else `Summary`; its icon is a spinner while it generates, then the template's icon, or `SparkleIcon` without a template), then `Memos` (`TextAlignLeftIcon`), then `Transcript` (`TranscriptAudioIcon`, replaced while recording by level sticks in `#ef4444`). The active tab changes on a hard cut.
- **Memo.** An empty block reads `Start writing...`. A task row leads with a 1em checkbox: 4px radius, 1.5px border in the foreground at 65%, filled with the foreground when done. Saved tasks are mirrored into `action_items`, which automations, the Cloud API and MCP read (`src/editor/tasks.rs`).
- **Summary.** The tab's button reads `Generate summary`. Until the first words arrive it shows one status line with a tip under it: `Analyzing structure...` (with an on-device model the tip is `On-device models can take a few minutes to warm up before text appears.`), or `Model is thinking...` for a reasoning model. Then the summary streams in under the note title, which is its first H1. Without a model the tab reads `Set up AI summaries` and offers `Get Pro` and `Add API key`.

Beats, in scene time:

1. Type the memo line with `typed()`, rendering the untyped remainder invisibly so it never reflows.
2. Cut in a task row and type it; tick its checkbox on the word that closes it.
3. Cut the switcher to the Summary tab. Press `Generate summary` for about 0.2s by darkening its background, then cut in the status line and its tip.
4. Stream the summary with `typed()` at about 60 chars/s, then run the yellow `.hl` sweep under the one sentence the voice stresses.

Anarlog has no inline AI suggestion, hand-off button or assistant line inside a memo: a memo is text and tasks, and questions go to the chat. Do not draw them.

### Chat composer

The "Ask anything" chat: `composer_surface` in `apps/desktop-gpui/src/chat/view.rs`, with `src/chat/composer.rs` and `src/chat/voice.rs`. It floats over the main surface or docks as a right panel.

- **Field.** Floating, it is one 40px pill: 1px border at 70% of the border colour, white, 16px left padding, the draft at 14px/20px. The placeholder is `Ask anything`, in the muted foreground. Docked as the right panel, the field grows taller and its actions sit under the draft.
- **Actions** at the field's right edge are 28px circles: the mic (`Mic01Icon`, muted foreground), then send (`ArrowUp02Icon` on the primary colour) once the draft has text. Docked, send always shows: an outlined circle with a dimmed icon while the draft is empty. While a reply streams, a stop circle (`SquareIcon`) replaces both. The field has no + button: + in the chat header starts a new chat, and files arrive as chips only by drop (paste inserts text).
- **Mentions.** `@` opens a menu of notes, people, organizations and folders. A chip shows the type icon and the label, cut at 20 characters with `…`.
- **Voice input.** The mic turns the action row into the voice row, and the draft stays mounted above it: `Starting…` with a spinner, then 14 waveform bars (1px wide, 3px apart, the muted foreground at 55%), the `m:ss` timer (it stops at 5:00), a 28px stop-listening circle (muted fill, `SquareIcon`) and, once the draft has text, send. Stopping shows `Transcribing…`, then the words land in the draft as editable text. They are not sent.
- **Sending** adds the message to the thread, and the reply streams in under it.

```css
.cmp {
  display: flex;
  align-items: center;
  min-height: 80px;
  padding: 0 12px 0 32px;
  border-radius: 40px;
  border: 2px solid hsl(24 6% 90% / 70%);
  background: #fff;
  font: 28px/40px system-ui;
  color: hsl(24 10% 10%);
}
.cmp-draft {
  flex: 1;
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
}
.cmp-draft:empty::before {
  content: "Ask anything";
  color: hsl(25 5% 45%);
}
.cbtn {
  flex: none;
  width: 56px;
  height: 56px;
  border-radius: 50%;
  display: grid;
  place-items: center;
  color: hsl(25 5% 45%);
}
.cbtn.send {
  background: hsl(24 10% 16%);
  color: hsl(60 9% 98%);
}
.vbar {
  width: 2px;
  border-radius: 1px;
  background: hsl(25 5% 45% / 55%);
}
```

```js
// voice.rs's WAVEFORM and bar_height on scene time: each bar swings between 45% and 100%
// of its height over a 700ms cycle, 70ms ahead of the bar before it.
const WAVEFORM = [3, 7, 5, 10, 6, 12, 8, 4, 9, 6, 11, 5, 8, 3];
const barHeight = (i, t) => {
  const phase = (((t / 0.7 + i * 0.1) % 1) + 1) % 1;
  return WAVEFORM[i] * (0.45 + (0.55 * (1 - Math.cos(phase * 2 * Math.PI))) / 2);
};
bars.forEach((b, i) => (b.style.height = `${2 * barHeight(i, t)}px`));
const s = Math.floor(Math.max(0, t - recAt));
timer.textContent = `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
```

### Dictation bar

System-wide dictation (`apps/desktop-gpui/src/dictation/`) is a Pro feature, off by default (`dictation_enabled: false`) and unavailable while a meeting records. Hold the shortcut (default `dictation_shortcut`: `Control+Alt+Space`; on macOS it can also be Fn or Right Command), speak, and release: the words go into the field that had focus. With `dictation_hands_free` on, recording continues after the key is released, until Done. Escape cancels.

- **Compact bar** (`dictation/overlay.rs`, built from `meeting/floating.rs`): always dark. A 100x38 pill holding a 62x30 stop pill (white at 10%) and a 30px expand circle (`ArrowExpandIcon`), with 4px padding. The surface is `#6e7066` at 78%, with a 0.5px outer hairline (white at 14%) and a 0.5px inner one (white at 28%) 1px inside it.
- **Level.** The stop pill holds five `#ff334d` bars, 3px wide with 2px gaps, 4-20px tall with the mic level. Hovered, it shows a 9px `#ff334d` square and `Done`; while finishing, a spinner.
- **Words** appear only in the expanded panel (360x430): the transcript in white at 15px/23px, with the words still being recognised faded by 40%. Before any arrive it reads `Starting…`, `Listening…` or `Finishing…`. Live preview is off by default (`dictation_live_preview: false`), and then the panel reads `Enable Live transcript preview in Settings → Dictation to see words as you speak.` A film that shows words turns preview on.
- **Position.** Bottom centre of the screen, 8px above its edge (`dictation/window.rs`). In a film, put it under the window it types into.
- The compact bar has no cancel button, no text and no dot grid. Do not add them.
- While a meeting records, the meeting's floating bar (`meeting/floating.rs`) uses the same parts, with stop and a live-caption toggle.

```css
.dict {
  position: relative;
  display: flex;
  align-items: center;
  width: 200px;
  height: 76px;
  padding: 0 8px;
  box-sizing: border-box;
  border-radius: 38px;
  border: 1px solid rgb(255 255 255 / 14%);
  background: rgb(110 112 102 / 78%);
}
.dict::after {
  content: "";
  position: absolute;
  inset: 1px;
  border-radius: 36px;
  border: 1px solid rgb(255 255 255 / 28%);
}
.dict-stop {
  width: 124px;
  height: 60px;
  border-radius: 30px;
  background: rgb(255 255 255 / 10%);
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
}
.dict-stop i {
  width: 6px;
  border-radius: 3px;
  background: #ff334d;
}
```

```js
// widgets.rs's dancing_bars, with the mic level from noise() so every render matches.
const level = (t) => clamp(0.35 + 0.45 * noise(3, t));
dictBars.forEach((b, i) => {
  const envelope = 1 - (Math.abs(i - 2) / 2) * 0.42;
  const wave = Math.sin(t * 8.5 + i * 0.68) * 0.5 + 0.5;
  const h = clamp(20 * (0.4 + level(t) * 0.9) * envelope * (0.4 + wave * 0.6), 4, 20);
  b.style.height = `${2 * h}px`;
});
```

Keycaps for the held shortcut are film chrome, not an exhibit: square, 1px `--line-strong` border, the glyph (`⌃`, `⌥`) or `SPACE` in mono uppercase. Press a key by moving it 4px down and switching its border to `--fg` while it is held.

### Dock and menu bar

Anarlog is a native app: it has a Dock tile with its app icon and a menu-bar tray icon (`apps/desktop-gpui/src/platform/tray.rs`).

- **Dock.** A flat strip with macOS's rounded ends, a 1px border and a translucent white fill, without backdrop blur or shadow. Tiles are about 112px. Anarlog's tile is the only real icon (see App icons); the others are blank neutral tiles, because the narrative rules keep real logos off screen. A running app has a small dot under its tile.
- **Launch.** Cut the running dot in under Anarlog's tile. Skip macOS's launch bounce: the film never bounces.
- **From a tile into a list**, such as meetings landing as rows in the SQLite inspector: run an orthogonal `.wire` from the tile to the list and move packets along it at constant speed with `along()`, as in the egress map. No arcs. Reveal the list one row at a time with `wipe()`.
- **Tray.** A monochrome template icon (`apps/desktop-gpui/assets/tray/tray_default.png`, 160px source) tinted to the menu bar. While recording it cycles `tray_recording_0.png` to `tray_recording_2.png` every 250ms: `frame = Math.floor((t - recAt) / 0.25) % 3`. Only `tray_degraded.png` has colour (amber). Its menu lists the agenda's events, then `Show events in menu bar`, `Open Anarlog`, `Start a new meeting`, `Settings`, the version, `Check for Updates`, `Hide` and `Quit`.

### App icons

The Dock icon is a setting: Settings → General → Advanced → App icon (`app_icons` in `apps/desktop-gpui/src/product/pages.rs`). The choices are Default, Production, Anagram, Blueprint, Sketch, Field Journal, Notepad, Stone, Typewriter Key and Walnut, from `apps/desktop-gpui/assets/product/app-icons/`; Production (`stable`), Anagram, Blueprint (`dev`) and Sketch (`staging`) have `-light` and `-dark` variants.

- The picker shows 64px tiles with a 12px radius. The selected one rises 6px over a sky-blue glow: keep the rise and leave out the glow. Without Pro, every other tile carries a 20px round lock badge (`LockPasswordIcon`) and cannot be picked.
- To show a change, hard-cut the Dock tile to the new icon on the word.
- Inline the PNGs as data URIs so `film.html` stays self-contained.

There is no Anarlog recipe for a hub of connected apps: Anarlog's connections are calendars, CRMs and AI providers, and the narrative rules keep their logos off screen. Name providers as `.route` rows in the BYOK router instead.

## End card

Under the returning wordmark (`MARK.endIn`): the promise line wipes in at +0.7s, `anarlog.so` follows at +1.4s, and the rails fade. Hold it until the music's ending has rung out.

## 9:16

The template's vertical rules (`.stage[data-format="9:16"]`) already move the copy to the top (headline 76px, footnote hidden), the demo box to x=100, y=560..1500, the mark to the bottom centre and the captions to y=1560. A scene that needs more adds its own `.stage[data-format="9:16"] #sN ...` rules in the film's CSS. Keep every demo 880px wide so it fits both formats unchanged.
