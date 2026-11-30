> **Dual-product note:** **anarlog** is actively developed and commercially supported as Fastrepl's open-source, local-first meeting notetaker (MIT community client + commercially licensed Enterprise controls and customer-hosted capture). **[char](https://char.com)** is Fastrepl's separate AI todo notepad product.

<div align="center">

<img width="110" src="apps/desktop-gpui/packaging/icons/stable/128x128@2x.png" alt="anarlog icon" />

<h1>anarlog</h1>

<p>
    <b>The privacy-first AI meeting notepad.</b>
    <br />
    Open source, local-first, and yours to fork. Granola, rearranged.
  </p>

<p>
    <a href="https://anarlog.so">Website</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/eu">EU &amp; GDPR</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/security">Security</a>
    &nbsp;•&nbsp;
    <a href="https://docs.anarlog.so">Docs</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/download">Download</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/discord">Discord</a>
    &nbsp;•&nbsp;
    <a href="https://www.reddit.com/r/anarlog/">r/anarlog</a>
    &nbsp;•&nbsp;
    <a href="https://x.com/anarlogapp">@anarlogapp</a>
  </p>

<p>
    <a href="https://github.com/fastrepl/anarlog/stargazers"><img src="https://img.shields.io/github/stars/fastrepl/anarlog?style=flat&color=ffe09d" alt="GitHub stars" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-black" alt="MIT license" /></a>
    <a href="https://anarlog.so/discord"><img src="https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white" alt="Discord" /></a>
    <a href="https://deepwiki.com/fastrepl/anarlog"><img src="https://deepwiki.com/badge.svg" alt="Ask DeepWiki" /></a>
  </p>

<img width="100%" src="apps/web/public/og.jpg" alt="anarlog" />

</div>

<br />

anarlog is an open-source alternative to Granola. It takes notes in your meetings without sending a bot to join the call: it listens to your device audio, can transcribe on your machine, and keeps app data in a local SQLite database.

It is built for people who want AI meeting notes without handing their conversations to someone else's cloud, and for anyone who needs to get a notetaker past a security review with a straight face.

## Why anarlog

- **No bot joins your call.** anarlog captures audio directly on your device. Nothing appears in the participant list, and nothing records from inside the meeting.
- **Local when you choose it.** On supported Macs, available built-in transcription models run on-device. Local Intelligence providers keep summaries and chat on your computer too.
- **Your data, in a format you can read.** Sessions, notes, and transcripts live in local SQLite. Recordings and attachments are plain local files. Export Markdown whenever it fits your workflow.
- **Bring your own AI.** Use a supported hosted provider, your own API key, or an OpenAI-compatible local server such as Ollama, LM Studio, or Unsloth.
- **Readable source, MIT.** The community application is MIT-licensed. Fork it, audit it, sell it, or build it yourself.
- **Cloud is opt-in, not required.** Hosted AI, encrypted CloudSync, and sharing exist when you want them. Nothing depends on them.
- **A front door for your org.** Source-visible enterprise components and commercial deployment options give security and IT teams a real path to yes.

## What runs where

| Part of the workflow         | Where it happens                                                  |
| ---------------------------- | ----------------------------------------------------------------- |
| Audio capture and recording  | Your device                                                       |
| Transcription                | Your device with an on-device model, or the provider you select   |
| Notes and transcript storage | Local SQLite plus local files                                     |
| AI summaries and chat        | Your choice: local model, your own API key, or optional hosted AI |
| Sync and sharing             | Off by default, opt-in encrypted CloudSync                        |

## How AI works

anarlog keeps audio transcription separate from the language model used for summaries and chat. You can change either one without changing the other.

| Stage                                       | App setting       | Anarlog Cloud                                                                                                                                            | Local or bring your own                                                                   |
| ------------------------------------------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| Audio → transcript                          | **Transcription** | Managed **Pro (Cloud)** prefers Soniox 6 for live and batch transcription, with Deepgram Nova 3 as primary fallback and other eligible fallbacks based on language and mode. | Soniqo or Apple Speech when available, or your selected transcription provider and model  |
| Transcript + memo → summary, title, or chat | **Intelligence**  | Managed **Auto** (also shown as Pro (Cloud)) currently uses the latest Claude Sonnet alias through OpenRouter.                                           | Your selected API, subscription, OpenAI-compatible server, or eligible Apple Intelligence |

The active provider and model are always visible under **Settings → Transcription** and **Settings → Intelligence**. Read [Models and providers](https://docs.anarlog.so/models-and-providers) for the current routes, local model list, and privacy boundaries.

## Get started

1. [Download Anarlog](https://anarlog.so/download) for macOS, Windows, or Linux.
2. Open it and join a meeting. anarlog records on your device and transcribes with the model you selected.
3. Generate a note, edit it like a document, and export Markdown when you need it.
4. Optional: connect an LLM provider or a local model in settings for summaries and chat.

Product docs live at [docs.anarlog.so](https://docs.anarlog.so). To build the desktop app or website from source, follow [Local development](#local-development).

## Repository map

| Path               | What lives there                                                                           |
| ------------------ | ------------------------------------------------------------------------------------------ |
| `apps/desktop-gpui` | Native Rust desktop app built on GPUI                                                      |
| `apps/web`          | anarlog.so website, account portal, and shared-note pages; not the desktop notepad         |
| `apps/api`          | Optional hosted services for AI, sync, sharing, and integrations                           |
| `apps/cli`          | Local CLI and MCP server                                                                   |
| `apps/mobile`       | iOS and Android client, available as a beta through TestFlight and Google Play             |
| `apps/stripe`       | Billing integration                                                                        |
| `apps/watch/apple`  | watchOS companion source built with the mobile app                                         |
| `crates/*`          | Rust libraries for audio capture, transcription, diarization, storage, and services        |
| `packages/*`        | Shared TypeScript packages for the editor, mobile DB runtime, Supabase helpers, and UI     |
| `supabase/`         | Hosted authentication, sharing, sync, billing, and Cloud API data                          |
| `skills/anarlog`    | Published agent skill for the CLI and MCP server                                           |
| `enterprise/`       | Source-visible enterprise components, commercially licensed                                |

## Local development

The local-first desktop app and website start without secrets. Hosted AI, CloudSync, authentication, billing, and connected integrations need their optional local services and configuration.

You need Node.js 22 or later, pnpm 11.1.1, Rust (`rust-toolchain.toml` for the root workspace and `apps/desktop-gpui/rust-toolchain.toml` for the desktop app), and [process-compose](https://f1bonacc1.github.io/process-compose/installation/) 1.122.0 or later (`brew install process-compose` on macOS). Apple Silicon Macs also need Xcode with its Metal Toolchain component to compile the MLX shader library (Xcode 26 and later: `DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer xcodebuild -downloadComponent MetalToolchain`); the Command Line Tools alone are not enough. On Debian or Ubuntu, the repository can install the required toolchains and system packages:

```bash
bash scripts/setup-linux.sh
```

Install the workspace and start the app you want to work on:

```bash
pnpm install --frozen-lockfile
pnpm dev:desktop
# or
pnpm dev:web
```

Process Compose builds shared UI first, manages the app processes, and saves logs under `.process-compose/`. Use `pnpm dev` for the combined desktop, web, API, and local Supabase stack after configuring the optional backend.

Read [CONTRIBUTING.md](CONTRIBUTING.md) for backend setup, process controls, validation commands, code ownership, and the contribution workflow. Ask [DeepWiki](https://deepwiki.com/fastrepl/anarlog) for a code-indexed explanation of a subsystem.

## Name history

**anarlog** started as **Hyprnote**, then briefly used the **char** name.

We later split the work into two products: **[char](https://char.com)** is Fastrepl's agentic todo notepad, and **anarlog** is Fastrepl's open-source, local-first meeting notetaker.

This repository is actively maintained and commercially supported for teams and enterprises (see [Enterprise](https://anarlog.so/enterprise) and [EU & GDPR](https://anarlog.so/eu)). Its community application stays MIT-licensed, forkable, buildable from source, and built for local notes you control.

If you came here from Granola, welcome. If you came here from Hyprnote, welcome back.

Either way, it's yours.

## Contributing

Issues, pull requests, bug reports, and docs fixes are all welcome.

- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- Join the community on [Discord](https://anarlog.so/discord) or [r/anarlog](https://www.reddit.com/r/anarlog/).

Contributions outside `enterprise/` are distributed under the MIT license.

## License

- Community application: [MIT](LICENSE)
- Enterprise components: [commercial](LICENSE.enterprise)
- Full boundary: [LICENSING.md](LICENSING.md)

Maintained by [fastrepl](https://github.com/fastrepl).

## Contributors

<a href="https://github.com/fastrepl/anarlog/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=fastrepl/anarlog" alt="Contributors" />
</a>
