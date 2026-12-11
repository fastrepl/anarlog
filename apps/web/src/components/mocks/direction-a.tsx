import "./mocks.css";

import { Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";

const navLinks = [
  { label: "Security", to: "/security/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "EU & GDPR", to: "/eu/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Changelog", to: "/changelog/" },
];

const facts = [
  {
    label: "Bot in the call",
    value: "None. Anarlog records microphone and system audio on the desktop.",
  },
  {
    label: "Where notes live",
    value:
      "A local SQLite file on each device. Cloud Sync is optional and end-to-end encrypted.",
  },
  { label: "Source", value: "MIT-licensed desktop client, public on GitHub." },
  {
    label: "Admin control",
    value: "managed_settings.json, SAML SSO and SCIM on Enterprise.",
  },
];

const modes = [
  {
    mode: "Local-only",
    note: "Apple Silicon",
    transcription: "On this device",
    summaries: "On this device",
    leaves: "No meeting content",
    local: true,
  },
  {
    mode: "Your own provider",
    note: "Mistral, Azure EU, internal gateway",
    transcription: "Your endpoint",
    summaries: "Your endpoint",
    leaves: "Audio and text for each request, to your provider",
    local: false,
  },
  {
    mode: "Anarlog Cloud",
    note: "Optional, hosted in the US",
    transcription: "Anarlog Cloud",
    summaries: "Anarlog Cloud",
    leaves: "Audio and text for each request. Audio is deleted after the job.",
    local: false,
  },
];

const policy = `{
  "schema_version": 1,
  "settings": {
    "cloud_sync_enabled": false,
    "telemetry_consent": false,
    "crash_reporting_consent": false,
    "audio_retention": "none",
    "current_stt_provider": "mistral"
  }
}`;

export function DirectionA() {
  return (
    <div className="mock-a min-h-screen">
      <MockNav />
      <main>
        <Hero />
        <FactStrip />
        <DataModes />
      </main>
    </div>
  );
}

function MockNav() {
  return (
    <header className="border-b border-[var(--a-line)]">
      <div className="mx-auto flex h-16 max-w-[1200px] items-center gap-8 px-5 md:px-8">
        <Link to="/" aria-label="Anarlog home" className="shrink-0">
          <AnarlogLogo className="h-[22px] w-auto" />
        </Link>
        <nav className="hidden items-center gap-6 text-[14px] text-[var(--a-muted)] lg:flex">
          {navLinks.map((link) => (
            <Link
              key={link.to}
              to={link.to}
              className="hover:text-[var(--a-ink)]"
            >
              {link.label}
            </Link>
          ))}
        </nav>
        <div className="ml-auto flex items-center gap-5">
          <a
            href="https://github.com/fastrepl/anarlog"
            className="a-mono hidden text-[13px] text-[var(--a-muted)] hover:text-[var(--a-ink)] md:inline"
          >
            GitHub 10.1k
          </a>
          <Link
            to="/download/"
            className="inline-flex h-9 items-center rounded-[6px] bg-[var(--a-ink)] px-4 text-[14px] font-medium text-white"
          >
            Download
          </Link>
          <details className="mock-nav-menu relative lg:hidden">
            <summary className="a-mono cursor-pointer text-[13px] text-[var(--a-muted)]">
              Menu
            </summary>
            <div className="absolute top-8 right-0 z-10 flex w-48 flex-col border border-[var(--a-line)] bg-white py-2 text-[14px]">
              {navLinks.map((link) => (
                <Link
                  key={link.to}
                  to={link.to}
                  className="px-4 py-2 hover:bg-[var(--a-panel)]"
                >
                  {link.label}
                </Link>
              ))}
            </div>
          </details>
        </div>
      </div>
    </header>
  );
}

function Hero() {
  return (
    <section className="mx-auto grid max-w-[1200px] gap-12 px-5 pt-14 pb-16 md:px-8 lg:grid-cols-12 lg:gap-10 lg:pt-24 lg:pb-24">
      <div className="lg:col-span-6">
        <p className="a-mono text-[12px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
          Desktop 2.0.13 · macOS, Windows, Linux
        </p>
        <h1 className="mt-5 text-[40px] leading-[1.05] font-semibold tracking-[-0.025em] md:text-[56px]">
          Meeting notes that live on the device, not in our cloud.
        </h1>
        <p className="mt-6 max-w-[34rem] text-[18px] leading-[1.6] text-[var(--a-muted)]">
          Anarlog records from your desktop with no bot in the call and writes
          notes, transcripts and recordings to a local file. Transcription and
          summaries run on the device, through your own provider, or on Anarlog
          Cloud. IT can lock that choice for everyone.
        </p>
        <div className="mt-9 flex flex-wrap items-center gap-x-6 gap-y-4">
          <Link
            to="/download/"
            className="inline-flex h-11 items-center rounded-[6px] bg-[var(--a-ink)] px-5 text-[15px] font-medium text-white"
          >
            Download for macOS
          </Link>
          <Link
            to="/security/"
            className="text-[15px] font-medium underline decoration-[var(--a-line)] underline-offset-[6px] hover:decoration-[var(--a-ink)]"
          >
            Read the security overview
          </Link>
        </div>
        <p className="a-mono mt-5 text-[12px] text-[var(--a-faint)]">
          Free for local use. No account needed.
        </p>
      </div>
      <div className="lg:col-span-6">
        <DataPathFigure />
      </div>
    </section>
  );
}

function DataPathFigure() {
  return (
    <figure className="border border-[var(--a-line)] bg-[var(--a-panel)] p-5 md:p-7">
      <figcaption className="a-mono flex items-baseline justify-between gap-4 text-[11px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
        <span>Fig. 1 · One meeting, local-only mode</span>
        <span className="hidden sm:inline">Default storage</span>
      </figcaption>
      <ol className="mt-6 space-y-0">
        <PathNode
          step="01"
          title="Microphone and system audio"
          detail="Captured by the desktop app. Nothing is added to the participant list."
        />
        <PathLink label="transcribed on this Mac" />
        <PathNode
          step="02"
          title="Anarlog desktop app"
          detail="Parakeet for speech, a local model for summaries."
        />
        <PathLink label="written to" />
        <PathNode
          step="03"
          title="~/Library/Application Support/anarlog/app.db"
          detail="Notes, transcripts and recordings. Audio retention can be set to none."
          mono
          badge="On device"
        />
      </ol>
      <div className="mt-6 border-t border-dashed border-[var(--a-line)] pt-5">
        <p className="a-mono text-[11px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
          Off in this mode · each is opt-in
        </p>
        <ul className="mt-3 grid gap-2 text-[14px] text-[var(--a-muted)] sm:grid-cols-3">
          <li className="border border-dashed border-[var(--a-line)] bg-white px-3 py-2">
            Your provider keys
          </li>
          <li className="border border-dashed border-[var(--a-line)] bg-white px-3 py-2">
            Anarlog Cloud (US)
          </li>
          <li className="border border-dashed border-[var(--a-line)] bg-white px-3 py-2">
            E2EE Cloud Sync
          </li>
        </ul>
      </div>
    </figure>
  );
}

function PathNode({
  step,
  title,
  detail,
  mono,
  badge,
}: {
  step: string;
  title: string;
  detail: string;
  mono?: boolean;
  badge?: string;
}) {
  return (
    <li className="flex gap-4 border border-[var(--a-line)] bg-white px-4 py-3.5">
      <span className="a-mono pt-[3px] text-[12px] text-[var(--a-faint)]">
        {step}
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <p
            className={
              mono ? "a-mono text-[13px] break-all" : "text-[15px] font-medium"
            }
          >
            {title}
          </p>
          {badge && (
            <span className="a-mono rounded-[3px] bg-[var(--a-local-bg)] px-1.5 py-0.5 text-[11px] text-[var(--a-local)]">
              {badge}
            </span>
          )}
        </div>
        <p className="mt-1 text-[13px] leading-[1.5] text-[var(--a-muted)]">
          {detail}
        </p>
      </div>
    </li>
  );
}

function PathLink({ label }: { label: string }) {
  return (
    <li
      aria-hidden="true"
      className="a-mono flex items-center gap-3 py-1.5 pl-[1.65rem] text-[11px] text-[var(--a-faint)]"
    >
      <span className="h-5 w-px bg-[var(--a-ink)]/40" />
      {label}
    </li>
  );
}

function FactStrip() {
  return (
    <section className="border-y border-[var(--a-line)]">
      <dl className="mx-auto grid max-w-[1200px] sm:grid-cols-2 lg:grid-cols-4">
        {facts.map((fact, index) => (
          <div
            key={fact.label}
            className={[
              "px-5 py-6 md:px-8",
              index > 0 ? "border-t border-[var(--a-line)] sm:border-t-0" : "",
              index % 2 === 1 ? "sm:border-l sm:border-[var(--a-line)]" : "",
              index > 1 ? "sm:border-t lg:border-t-0" : "",
              index === 2 ? "lg:border-l lg:border-[var(--a-line)]" : "",
            ].join(" ")}
          >
            <dt className="a-mono text-[11px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
              {fact.label}
            </dt>
            <dd className="mt-2 text-[15px] leading-[1.5]">{fact.value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}

function DataModes() {
  return (
    <section className="mx-auto max-w-[1200px] px-5 py-20 md:px-8 lg:py-28">
      <div className="max-w-[44rem]">
        <p className="a-mono text-[12px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
          Data handling
        </p>
        <h2 className="mt-4 text-[30px] leading-[1.15] font-semibold tracking-[-0.02em] md:text-[38px]">
          Choose where each step runs. Lock it for the whole company.
        </h2>
        <p className="mt-5 text-[17px] leading-[1.6] text-[var(--a-muted)]">
          Notes are stored on the device in every mode. What changes is where
          audio and text go for transcription and summaries.
        </p>
      </div>

      <div className="mt-12 grid gap-10 lg:grid-cols-12">
        <div className="lg:col-span-7">
          <table className="hidden w-full border-collapse text-left text-[14px] md:table">
            <thead>
              <tr className="a-mono text-[11px] tracking-[0.04em] text-[var(--a-faint)] uppercase">
                <th className="border-b border-[var(--a-ink)] py-3 pr-4 font-normal">
                  Mode
                </th>
                <th className="border-b border-[var(--a-ink)] py-3 pr-4 font-normal">
                  Transcription
                </th>
                <th className="border-b border-[var(--a-ink)] py-3 pr-4 font-normal">
                  Summaries
                </th>
                <th className="border-b border-[var(--a-ink)] py-3 font-normal">
                  Leaves the device
                </th>
              </tr>
            </thead>
            <tbody>
              {modes.map((row) => (
                <tr key={row.mode} className="align-top">
                  <td className="border-b border-[var(--a-line)] py-4 pr-4">
                    <p className="text-[15px] font-medium">{row.mode}</p>
                    <p className="mt-0.5 text-[13px] text-[var(--a-faint)]">
                      {row.note}
                    </p>
                  </td>
                  <td className="border-b border-[var(--a-line)] py-4 pr-4">
                    {row.transcription}
                  </td>
                  <td className="border-b border-[var(--a-line)] py-4 pr-4">
                    {row.summaries}
                  </td>
                  <td className="border-b border-[var(--a-line)] py-4">
                    <LeavesCell local={row.local} text={row.leaves} />
                  </td>
                </tr>
              ))}
            </tbody>
          </table>

          <div className="space-y-4 md:hidden">
            {modes.map((row) => (
              <div key={row.mode} className="border border-[var(--a-line)] p-4">
                <p className="font-medium">{row.mode}</p>
                <p className="text-[13px] text-[var(--a-faint)]">{row.note}</p>
                <dl className="mt-3 grid grid-cols-[8.5rem_1fr] gap-x-3 gap-y-2 text-[14px]">
                  <dt className="a-mono text-[11px] text-[var(--a-faint)] uppercase">
                    Transcription
                  </dt>
                  <dd>{row.transcription}</dd>
                  <dt className="a-mono text-[11px] text-[var(--a-faint)] uppercase">
                    Summaries
                  </dt>
                  <dd>{row.summaries}</dd>
                  <dt className="a-mono text-[11px] text-[var(--a-faint)] uppercase">
                    Leaves device
                  </dt>
                  <dd>
                    <LeavesCell local={row.local} text={row.leaves} />
                  </dd>
                </dl>
              </div>
            ))}
          </div>

          <p className="mt-5 text-[13px] leading-[1.6] text-[var(--a-faint)]">
            Built-in on-device models need Apple Silicon. On other hardware,
            point Anarlog at a local server such as Ollama or LM Studio.
          </p>
        </div>

        <div className="lg:col-span-5">
          <div className="border border-[var(--a-line)]">
            <div className="a-mono flex items-center justify-between border-b border-[var(--a-line)] bg-[var(--a-panel)] px-4 py-2.5 text-[12px] text-[var(--a-muted)]">
              <span>managed_settings.json</span>
              <span className="text-[var(--a-faint)]">MDM</span>
            </div>
            <pre className="a-mono overflow-x-auto px-4 py-4 text-[13px] leading-[1.65]">
              {policy}
            </pre>
          </div>
          <p className="mt-4 text-[14px] leading-[1.6] text-[var(--a-muted)]">
            Push one file with your MDM. Locked settings show
            <span className="font-medium text-[var(--a-ink)]">
              {" "}
              Set by your IT administrator{" "}
            </span>
            in the app, and users can't change them.
          </p>
          <a
            href="https://docs.anarlog.so"
            className="mt-4 inline-block text-[14px] font-medium underline decoration-[var(--a-line)] underline-offset-[6px] hover:decoration-[var(--a-ink)]"
          >
            Managed deployment guide
          </a>
        </div>
      </div>
    </section>
  );
}

function LeavesCell({ local, text }: { local: boolean; text: string }) {
  return (
    <span className="inline-flex items-start gap-2">
      <span
        aria-hidden="true"
        className={[
          "mt-[7px] size-2 shrink-0 rounded-full",
          local ? "bg-[var(--a-local)]" : "bg-[var(--a-leaves)]",
        ].join(" ")}
      />
      <span className={local ? "font-medium text-[var(--a-local)]" : ""}>
        {text}
      </span>
    </span>
  );
}
