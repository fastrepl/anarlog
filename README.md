<div align="center">

<img width="110" src="apps/desktop-gpui/packaging/icons/stable/128x128@2x.png" alt="anarlog icon" />

<h1>anarlog</h1>

<p><b>Open-source, local-first AI meeting notes.</b></p>

<p>
    <a href="https://anarlog.so">Website</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/download">Download</a>
    &nbsp;•&nbsp;
    <a href="https://docs.anarlog.so">Docs</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/eu">EU &amp; GDPR</a>
    &nbsp;•&nbsp;
    <a href="https://anarlog.so/security">Security</a>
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

<img width="100%" src="assets/readme/anarlog-2.0-demo.gif" alt="Anarlog 2.0 demo: a meeting note with its summary and transcript, then on-device transcription and local model settings." />

</div>

<br />

anarlog is an open-source alternative to Granola. It takes notes in your meetings without sending a bot to join the call: it listens to your device audio, can transcribe on your machine, and keeps your notes in a local SQLite database.

<a id="get-started"></a>

## Install

| Platform                                     | How to install                                                                                                                       | Status |
| -------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | ------ |
| macOS 15 or later (Apple Silicon or Intel)   | `brew install --cask anarlog`, or the DMG from [anarlog.so/download](https://anarlog.so/download)                                     |        |
| Linux: Debian, Ubuntu                        | Signed APT repository, [commands below](#apt-repository-debian-and-ubuntu)                                                           | Beta   |
| Linux: AppImage, `.deb`, Arch Linux PKGBUILD | [anarlog.so/download](https://anarlog.so/download) and the [desktop installation guide](https://docs.anarlog.so/desktop-installation) | Beta   |
| Windows x64                                  | Installer or Microsoft Store from [anarlog.so/download](https://anarlog.so/download)                                                 | Beta   |

Every release, with a SHA-256 checksum for each build, is on [GitHub Releases](https://github.com/fastrepl/anarlog/releases/latest).

Live on-device transcription (Soniqo, Apple Speech) needs a supported Apple Silicon Mac. Built-in Whisper models also transcribe on your device on Apple Silicon, Windows, and Linux (x86-64 needs a CPU with AVX2), in batches rather than live. On Intel Macs, use a local transcription server or a provider you choose.

### APT repository (Debian and Ubuntu)

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://anarlog.so/apt/anarlog-archive-keyring.asc \
  | sudo tee /etc/apt/keyrings/anarlog.asc > /dev/null
sudo chmod a+r /etc/apt/keyrings/anarlog.asc

sudo tee /etc/apt/sources.list.d/anarlog.sources > /dev/null <<'EOF'
Types: deb
URIs: https://anarlog.so/apt
Suites: stable
Components: main
Signed-By: /etc/apt/keyrings/anarlog.asc
EOF

sudo apt update && sudo apt install anarlog
```

New releases then arrive through `apt upgrade`. Next, [record your first meeting](https://docs.anarlog.so/quickstart).

## Anarlog 2.0: rebuilt in GPUI

Anarlog 2.0 replaces the Tauri and system WebView shell with a native Rust UI built on [GPUI](https://www.gpui.rs/). Your notes stay in the same local SQLite database. On macOS, compared with 1.4.35:

| Measurement (macOS)           | 1.4.35     | 2.0      |
| ----------------------------- | ---------- | -------- |
| Cold launch (5,000-note list) | 4,404.8 ms | 248.7 ms |
| Idle memory (window visible)  | 985.1 MiB  | 52.2 MiB |

Linux and Windows results, the test fixture, and caveats are in [Rebuilding Anarlog in GPUI](https://anarlog.so/blog/rebuilding-anarlog-in-gpui/). Release notes live in the [changelog](https://anarlog.so/changelog).

## Why anarlog

- **No bot joins your call.** anarlog captures audio directly on your device. Nothing appears in the participant list.
- **Local when you choose it.** Built-in transcription models run on-device: live on supported Apple Silicon Macs, and Whisper in batches on Apple Silicon, Windows, and Linux. Local model servers such as Ollama or LM Studio keep summaries and chat on your computer too.
- **Your data, in a format you can read.** Notes and transcripts live in local SQLite, recordings are local files, and you can export Markdown whenever you want.
- **Bring your own AI.** Use your own API key with a supported provider, or any OpenAI-compatible local server.
- **Cloud is optional.** Local recording and notes don't require an account. Hosted AI, encrypted CloudSync, and sharing are Anarlog Pro features, and Anarlog Cloud runs in the US. CloudSync is on by default for Pro and starts once encryption setup finishes; you can turn it off in **Settings → Notes and sync**.
- **MIT-licensed.** Fork it, audit it, or build it yourself.

## What runs where

| Part of the workflow         | Where it happens                                                                                                                                                                                                                                                                                                                                                                                                           |
| ---------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Audio capture and recording  | Your device                                                                                                                                                                                                                                                                                                                                                                                                                |
| Transcription                | Your device with an on-device model or local server, or the provider you select                                                                                                                                                                                                                                                                                                                                            |
| Notes and transcript storage | Local SQLite plus local files                                                                                                                                                                                                                                                                                                                                                                                              |
| AI summaries and chat        | Your choice: local model, your own API key, or optional Anarlog Cloud (US)                                                                                                                                                                                                                                                                                                                                                 |
| Sync                         | Local only without Pro. With Pro, CloudSync is on by default and starts once encryption setup finishes; turn it off in **Settings → Notes and sync**                                                                                                                                                                                                                                                                       |
| Sharing                      | Only when you share, or set a folder to share new notes. A note share sends the title, meeting time, participants, and summary, keeps the summary updated while shared, and adds the recording only if you turn on **Share audio**. A folder share sends its instructions and every note inside it (the summary, or the note text when there is none), without recordings. See [Sharing](https://docs.anarlog.so/sharing). |

## How AI works

anarlog keeps audio transcription separate from the language model used for summaries and chat. You can change either one without changing the other.

| Stage                                       | App setting                 | Anarlog Cloud (optional, runs in the US)                                                                                                                                     | Local or bring your own                                                                                                                                                |
| ------------------------------------------- | --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Audio → transcript                          | **AI → Transcription**      | Managed **Pro (Cloud)** prefers Soniox 6 for live and batch transcription, with Deepgram Nova 3 as primary fallback and other eligible fallbacks based on language and mode. | Soniqo or Apple Speech (live) on supported Apple Silicon Macs, Whisper (batch) on Apple Silicon, Windows, and Linux, or your selected transcription provider and model |
| Transcript + memo → summary, title, or chat | **AI → Summaries and chat** | Managed **Auto** (also shown as Pro (Cloud)) currently uses the latest Claude Sonnet alias through OpenRouter.                                                               | Your selected API, subscription, OpenAI-compatible server such as Ollama, or eligible Apple Intelligence                                                               |

Your selected provider and model, or the managed route, are always visible under **Settings → AI**. Read [Models and providers](https://docs.anarlog.so/models-and-providers) for the current routes, local model list, and privacy boundaries.

## CLI and MCP

The `anarlog` command is a CLI and a local MCP server in one executable. It reads the desktop app's local database, so agents can search and read your meetings without a cloud account. Install it from **Settings → Integrations** (under **Advanced**, then **CLI & MCP**) in direct-download builds of the desktop app. The Mac App Store build doesn't include it, so build it from source there:

```bash
cargo install --locked --path apps/cli
anarlog --version
```

To connect an MCP client over stdio:

```json
{
  "mcpServers": {
    "anarlog": {
      "command": "anarlog",
      "args": ["mcp"]
    }
  }
}
```

The local server opens no port and sends no meeting data to Anarlog's servers. See [CLI installation](https://docs.anarlog.so/installation) and [MCP for agents](https://docs.anarlog.so/agents/mcp).

## Bug reports and feedback

GitHub Issues and Discussions are turned off for this repository. Report bugs and request features on [Discord](https://anarlog.so/discord), and include your operating system and Anarlog version.

## Repository map

| Path                | What lives there                                                                       |
| ------------------- | -------------------------------------------------------------------------------------- |
| `apps/desktop-gpui` | Native Rust desktop app built on GPUI                                                  |
| `apps/web`          | anarlog.so website, account portal, and shared-note pages; not the desktop notepad     |
| `apps/api`          | Optional hosted services for AI, sync, sharing, and integrations                       |
| `apps/cli`          | Local CLI and MCP server                                                               |
| `apps/mobile`       | iOS and Android client source                                                          |
| `apps/stripe`       | Billing integration                                                                    |
| `apps/watch/apple`  | watchOS companion source built with the mobile app                                     |
| `crates/*`          | Rust libraries for audio capture, transcription, diarization, storage, and services    |
| `packages/*`        | Shared TypeScript packages for the editor, mobile DB runtime, Supabase helpers, and UI |
| `supabase/`         | Hosted authentication, sharing, sync, billing, and Cloud API data                      |
| `skills/anarlog`    | Published agent skill for the CLI and MCP server                                       |
| `enterprise/`       | Source-visible enterprise components, commercially licensed                            |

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

Fastrepl now builds two products. **anarlog** is Fastrepl's open-source, local-first meeting notetaker, actively developed and commercially supported for teams and enterprises: an MIT-licensed community client plus commercially licensed enterprise controls and customer-hosted capture (see [Enterprise](https://anarlog.so/enterprise) and [EU & GDPR](https://anarlog.so/eu)). **[char](https://char.com)** is Fastrepl's separate AI todo notepad.

The community application stays MIT-licensed, forkable, buildable from source, and built for local notes you control.

If you came here from Granola, welcome. If you came here from Hyprnote, welcome back.

Either way, it's yours.

## Contributing

Pull requests and docs fixes are welcome.

- Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.
- Report bugs on [Discord](https://anarlog.so/discord).
- Join the community on Discord or [r/anarlog](https://www.reddit.com/r/anarlog/).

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
