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

## Note — session detail (`note.svg`)

- Header: back arrow (left), overflow menu (right).
- Editable title, then a free-form note body filling the screen.
- While listening, a bottom sheet sits at the bottom: a chevron handle above a red rounded panel with a live mic-driven waveform. Tapping the waveform stops listening and saves the recording as the session's audio attachment.
- Tapping the chevron expands the sheet to show recording status and duration. Live transcript is deliberately not shown — the phone sits on the table during in-person conversations; transcription happens after the recording syncs.

## Direction

- Local-first: reads and writes go to the on-device SQLite database (canonical schema from `crates/db-app`, transport via `crates/mobile-bridge`), never gated on network.
- Scope bias per ANLG-70: meeting recall, notes, summaries, transcripts, lightweight capture.
