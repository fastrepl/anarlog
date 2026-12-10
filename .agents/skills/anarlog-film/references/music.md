# Music

Every Anarlog film uses the same instrumental theme, cut once into three parts that every film reuses:

- **Opening** (about 2 bars) under the wordmark wipe and the opening line.
- **Bed**, looped quietly under the narration.
- **Ending**, from just after the last word, under the end card, ringing out. The film holds the end card until it has.

One take means one key, tempo and sound across the series, and seamless joins. The narration is never touched: only the music is cut, levelled and held under it.

## The theme

**Status: proposed.** No take has been generated or uploaded yet. Until John approves one, films ship the voice-only mux (see [Before the theme exists](#before-the-theme-exists)).

- **Mood.** Minimal architectural electronics with a muted analog dark pulse: the opposite of a feel-good product jingle. Cold and precise under the red-zone scenes, warming slightly by the end card without resolving into a pop chorus. Never reuse Char's theme.
- **Tempo and metre.** 96 BPM in 4/4, so a bar is exactly 2.5s and every cut lands on round numbers.
- **Key and harmony.** A minor. A four-bar cycle, `Am(add9)` for two bars, `Fmaj7`, then `Esus4`, so each 8-bar phrase plays it twice and its last bar leads back into its first. The final chord is a sustained `Am(add9)` with the filter fully open: warmer, still unresolved.
- **Instrumentation.**
  - Pulse: a muted analog mono synth playing eighth notes on A through a resonant low-pass filter. It carries the piece.
  - Kick: dry and tight, on beats 1 and 3.
  - Hats: soft closed sixteenths, low in the mix.
  - Sub: a deep sine on the chord roots.
  - Arpeggio: filtered sixteenths over the chord tones, behind the pulse.
  - Plucks: sparse glassy FM plucks, one or two per bar, high register, in Verse B only.
  - No lead melody, vocals, risers, drops, brass or guitar: nothing competes with the voice.

Structure of the take, in bars from its first downbeat (bar 0):

| Bars  | Section | What plays                                                           |
| ----- | ------- | -------------------------------------------------------------------- |
| 0-3   | Intro   | The pulse alone, filter slowly opening; the arpeggio enters at bar 2 |
| 4-11  | Verse A | Kick, sub and hats enter under the pulse and arpeggio; no melody     |
| 12-19 | Verse B | The same groove plus the sparse plucks                               |
| 20-23 | Outro   | Kick and hats drop out, the pulse thins                              |
| 24    | Final   | One sustained `Am(add9)`, filter open, ringing out for about 4s      |

The parts it is cut into:

| Part    | Bars   | Length at 96 BPM      | What plays                                                       |
| ------- | ------ | --------------------- | ---------------------------------------------------------------- |
| Take    | all    | about 65s             | The whole theme                                                  |
| Opening | `-2`   | 5.0s, plus any pickup | The pulse alone, filter opening, under the wordmark and line one |
| Bed     | `4-12` | 20.0s (8 bars)        | Verse A: no plucks, so nothing competes with the voice           |
| Ending  | `23-`  | about 6.5s            | The last outro bar, then the final chord and its ring-out        |

These bar numbers are the plan. Take the real ones from the chosen take (see [Cutting the parts](#cutting-the-parts)) and update both tables.

## Getting the music

Once John approves a take, it and its parts live in the public static bucket under `anarlog/films/music/` (R2 `fastrepl-static-assets`, served at `https://static.fastrepl.com/anarlog/films/music/...`). Fetch the parts into the film folder:

```sh
B=https://static.fastrepl.com/anarlog/films/music; curl -fsS --create-dirs -o music/opening.wav $B/<opening file> -o music/bed.wav $B/<bed file> -o music/ending.wav $B/<ending file>
```

When they are uploaded, put each file's URL, size, duration and SHA-1 in this table, and the real filenames in the command above:

| File    | URL          | Size, duration | SHA-1 |
| ------- | ------------ | -------------- | ----- |
| Take    | not uploaded |                |       |
| Opening | not uploaded |                |       |
| Bed     | not uploaded |                |       |
| Ending  | not uploaded |                |       |

Uploading is John's step, never an agent's. `publishObject` in `apps/web/scripts/r2-assets.mjs` uploads once, refuses different bytes at a published path and checks the public URL; it reads the `ANARLOG_R2_*` credentials from Infisical. Published objects are never replaced: a new cut gets new filenames (content hash in the name), so earlier films keep their parts.

Fetch the take only to cut new parts.

## Making the theme (Suno)

Generate only with John's OK, on a paid plan (Suno grants commercial use only for songs made while subscribed), within the credits already on the account. Never buy credits or change the plan.

- **Custom** (Advanced) mode, latest model. At 96 BPM a bar is 2.5s.
- **Style:**

  > instrumental, minimal architectural electronic, muted analog synth pulse, 96 BPM, 4/4, A minor, dry tight kick on 1 and 3, soft closed hats, deep sine sub bass, filtered arpeggio, sparse glassy FM plucks, cold precise mix, restrained, steady tempo, no lead melody, documentary tension, ends on one sustained chord

- **Exclude styles:**

  > vocals, voice, choir, humming, funk, brass, saxophone, guitar solo, risers, EDM drop, trap hats, distortion, cinematic hits, piano ballad

- **Lyrics box:** section tags only, no words. Advanced mode has no Instrumental toggle; the exclude list keeps vocals out.

  ```
  [Intro]
  [Instrumental: analog pulse alone, filter slowly opening, arpeggio enters, clean downbeat]
  [Verse]
  [Instrumental: kick and sub enter, soft hats, steady pulse, no melody]
  [Verse]
  [Instrumental: same groove, add sparse glassy plucks]
  [Outro]
  [Instrumental: kick and hats drop out, pulse thins, one warm sustained chord, ring out]
  [End]
  ```

Generate several takes. Pick the one where:

- the tempo holds steady through Verse A, so the bed loops;
- Verse A has no lead line competing with the voice;
- it ends on a clean sustained chord.

If the ending is weak, use **Extend** from the end of Verse B with `[Outro] [End]`. Download the WAV.

## Cutting the parts

Find the take's tempo and its first downbeat (bar 0) from a low-frequency onset plot of the kick; check the final chord sits on the same grid. Then choose bar ranges:

- **Opening:** about 5s. `-2` starts at the take's first sample, keeping any pickup before bar 0.
- **Bed:** one 8-bar phrase that loops: its last bar must lead back into its first.
- **Ending:** one bar before the final chord, to the end. It plays after the last word: a bar of the thinned pulse, the chord, then the ring-out.

```sh
python3 "$SK"/scripts/music.py cut take.wav music <bpm> <downbeat> -2 <bed> <lastBar-1>-
```

This writes `music/opening.wav`, `music/bed.wav` and `music/ending.wav`. Cut again only if the take changes; then upload and update [Getting the music](#getting-the-music).

### The proposed take

Planned at 96 BPM with the final chord at bar 24, the cut is:

```sh
python3 "$SK"/scripts/music.py cut take.wav music 96 <downbeat> -2 4-12 23-
```

Measure `<downbeat>` and the real tempo from the take, and move the bar ranges to where its Verse A and final chord actually fall.

## Laying it under a film

```sh
python3 "$SK"/scripts/music.py bed music <NARRATION_AT> <endAt> music.wav
MUSIC=music.wav bash "$SK"/scripts/mux.sh frames film.mp4 narration-1.mp3 <NARRATION_AT>
```

- **`endAt`** is about 0.15s after the narration's last word, in film time. Take it from the last stretch `voice-lines.py` prints.
- `music.py bed` prints `film_end`, when the ending has rung out. Make it the film's last `TIME_MAP` time by holding the end card (`[DURATION, ...], [DURATION, film_end]`), then render the frames.

`music.py bed` lays the parts out like this:

- The opening starts at 0.
- The ending starts at `endAt`.
- The bed loops between them, counted back from `endAt` so whole bars lead into the ending.
- The bed dissolves in under the opening's last second. That is the one join that can fall between bars, and the dissolve hides it.

It sets the levels like this:

- The opening and ending play at -27 LUFS, a little under the voice.
- From `NARRATION_AT` to `endAt`, the music sits a steady 15dB lower, about 20 LU under a v4 take. It eases down over 0.8s as the voice starts and comes back up in the 0.3s before the ending.
- There is no ducking, so it never swells in the pauses.

`mux.sh` then mixes the music under the take, which it adds sample for sample unchanged. If the music sounds too loud or too quiet, change `LEVEL_LUFS` or `UNDER_DB` in `music.py`. Never change the take.

## Before the theme exists

Mux the voice-only cut (no `MUSIC`) and say so in the delivery. Do not borrow Char's music or stock tracks.

## Checking

The music fills the take's pauses, so check sync on the voice-only mux (see [verify.md](verify.md)). Then listen to the music mix at three places:

- the first line, where the music should settle low as the voice starts;
- a long pause, where it should stay at the same quiet level;
- the last word, after which the ending should come up and ring out before the film ends.
