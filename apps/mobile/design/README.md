# Mobile UX design

Lofi mockups for Anarlog mobile v1 (originals were hand-drawn wireframes, 2026-07-26, recreated here as SVG).

Linear project: https://linear.app/fastrepl-inc/project/anarlog-mobile-3ccc6cca38c1

## Onboarding

- Follows desktop onboarding: a Geist Mono "Welcome to Anarlog", finished steps as small checked lines, one active step, and later steps hidden, over the same landscape art. Actions sit at the bottom, within thumb reach.
- Steps: account (send the desktop link, or sign in), microphone, ready. Only a first sign-in on a device opens the last two, and an interrupted setup resumes there.
- The microphone step has no Skip until the system prompt is answered. After a refusal it offers Skip, and Settings once the system no longer shows its prompt.
- Sheets, browser sign-in, permission prompts and switches stay native. Switches use desktop's neutral colors, never the system accent.

## Home — session timeline (`home.svg`)

- Follows desktop Home: flat muted header icons, Geist Mono day labels, and rows that lead with a calendar or note icon. Home draws no glass of its own; context menus, sheets and pull-to-refresh stay native.
- Header: profile avatar (left, opens settings), new note and search (right).
- Sessions grouped by day, reverse chronological: Tomorrow above Today above Yesterday.
- Within Today, upcoming sessions render above a red "now" divider (dot + full-bleed line); past sessions render below it. The upcoming row shows a relative time label ("10 mins later").
- Session rows, like the desktop library: borderless, filled while pressed, under a muted day label. Each row shows the title, an overflow ellipsis and a relative time subtitle; large text gives the title a second line. Untitled sessions show a placeholder title.
- Pinned bottom: large "Start listening" pill in desktop's gold Record fill with a microphone icon, the same in light and dark. The list fades out beneath it. Starts a new session and opens the note screen in listening mode.
- Empty: "No meetings yet" with a line pointing at Start listening. A failed load shows Retry in the same place.

## Search and rename

- One solid panel in desktop's search and dialog style, with no glass: Search hangs from the top of the screen, and Rename note sits above the keyboard. Pull the handle or the header down to close, or use Cancel, a tap outside, or Android back.
- Search: the field with Clear and Cancel, monospaced uppercase group headings, and the same rows as Home. Clear empties the query and keeps the keyboard.
- Rename: a centered Geist Mono title, a pill field that darkens its border when focused, then Cancel (outline) and Rename (filled) side by side. Pulling down springs back while the title has unsaved edits or is saving.

## Note — session detail (`note.svg`)

- Header: flat muted back arrow (left) and overflow menu (right). Below them, desktop's large editable title, which wraps up to three lines, then the note body.
- While listening, a panel in desktop's dock style sits above the tabs, where Start listening was: gold while getting ready, red with moving bars and elapsed time while recording, plain while saving or when something needs attention. Only its button acts, so a stray tap can't stop a recording. With reduced motion a microphone replaces the bars.
- With the keyboard open, the editor controls sit on top of it in desktop's format bar style.
- Note controls draw no glass of their own; the tab bar, sheets, menus and prompts stay native.

## Settings

- Follows desktop Settings: a Geist Mono page title on the left under a flat muted back arrow, semibold section titles, and rounded groups with full-width dividers. Pages scroll under the title.
- The first screen lists pages in desktop's sidebar order under its monospaced uppercase group labels. The account row comes first with the avatar and email, unlabeled like desktop's identity row.
- Android draws desktop's outlined groups. iOS keeps the native grouped form, filled with the muted surface because SwiftUI rows can't take an outline, and the first screen matches it.
- The Action Button guide, opened from Home or Recording, uses the same title and groups. Its steps are one group, with the illustration above and Done pinned at the bottom.
- The Android Pro page uses the same title and one group, scrolling above the pinned View plans button. iOS opens Account instead.
- Switches, pickers, alerts, the keyboard and swipe back stay native, in desktop's neutral colors. A switch acts only on its own control, as on desktop's privacy page.

## App lock

- Follows desktop's lock screen: a lock in a muted circle, a Geist Mono title and one filled Unlock button, centered on the app's background. It scrolls when large text needs more room.
- The Face ID, fingerprint and passcode prompt stays native and opens only after a tap on Unlock.

## Direction

- Local-first: reads and writes go to the on-device SQLite database (canonical schema from `crates/db-app`, transport via `crates/mobile-bridge`), never gated on network.
- Scope bias per ANLG-70: meeting recall, notes, summaries, transcripts, lightweight capture.
