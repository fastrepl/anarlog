import "./mocks.css";

import { Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";

const navLinks = [
  { label: "Security", to: "/security/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Changelog", to: "/changelog/" },
];

const commitments = [
  {
    title: "Nothing joins the call",
    body: "Anarlog records your microphone and system audio from the desktop. No bot appears in the participant list.",
    image: "/mocks/app-live-transcript.webp",
    alt: "Anarlog transcribing a live meeting, with the recording control in the toolbar",
    width: 1400,
    height: 660,
  },
  {
    title: "You see where AI runs",
    body: "Each step names where it runs: on this device, with your own provider, or on Anarlog Cloud and its region.",
    image: "/mocks/app-ai-local.webp",
    alt: "AI settings showing transcription on this device and summaries on Anarlog Cloud in the US",
    width: 1240,
    height: 490,
  },
  {
    title: "IT can lock the choice",
    body: "A managed settings file pins providers, retention and sync for every device. Locked settings say so in the app.",
    image: "/mocks/app-ai-managed.webp",
    alt: "AI settings locked by an IT administrator to Azure providers in West Europe",
    width: 1240,
    height: 715,
  },
];

export function DirectionB() {
  return (
    <div className="mock-b min-h-screen">
      <MockNav />
      <main>
        <Hero />
        <Commitments />
      </main>
    </div>
  );
}

function MockNav() {
  return (
    <header className="mx-auto flex h-20 max-w-[1120px] items-center gap-8 px-5 md:px-8">
      <Link to="/" aria-label="Anarlog home" className="shrink-0">
        <AnarlogLogo className="h-6 w-auto" />
      </Link>
      <nav className="ml-auto hidden items-center gap-7 text-[15px] text-[var(--b-muted)] md:flex">
        {navLinks.map((link) => (
          <Link
            key={link.to}
            to={link.to}
            className="hover:text-[var(--b-ink)]"
          >
            {link.label}
          </Link>
        ))}
      </nav>
      <Link
        to="/download/"
        className="ml-auto inline-flex h-10 items-center rounded-full bg-[var(--b-ink)] px-5 text-[14px] font-medium text-[var(--b-page)] md:ml-0"
      >
        Download
      </Link>
    </header>
  );
}

function Hero() {
  return (
    <section className="px-5 pt-14 md:px-8 md:pt-24">
      <div className="mx-auto max-w-[860px] text-center">
        <p className="text-[14px] text-[var(--b-muted)]">
          For Mac, Windows and Linux. Open source.
        </p>
        <h1 className="b-serif mt-6 text-[46px] leading-[1.02] tracking-[-0.015em] text-balance md:text-[80px]">
          The AI notepad for private meetings.
        </h1>
        <p className="mx-auto mt-7 max-w-[36rem] text-[18px] leading-[1.6] text-[var(--b-muted)] md:text-[19px]">
          Write your own notes while Anarlog transcribes from your desktop. No
          bot joins the call, and your notes stay on your computer unless you
          choose otherwise.
        </p>
        <div className="mt-9 flex flex-wrap items-center justify-center gap-x-7 gap-y-4">
          <Link
            to="/download/"
            className="inline-flex h-12 items-center rounded-full bg-[var(--b-ink)] px-6 text-[15px] font-medium text-[var(--b-page)]"
          >
            Download for Mac
          </Link>
          <Link
            to="/security/"
            className="text-[15px] text-[var(--b-ink)] underline decoration-[var(--b-line)] underline-offset-[6px] hover:decoration-[var(--b-ink)]"
          >
            How Anarlog handles your data
          </Link>
        </div>
      </div>

      <figure className="mx-auto mt-16 max-w-[1120px] md:mt-20">
        <div className="overflow-hidden rounded-[14px] border border-[var(--b-line)] bg-white">
          <picture>
            <source
              media="(min-width: 768px)"
              srcSet="/mocks/app-note-summary.webp"
            />
            <img
              src="/mocks/app-note-summary-pane.webp"
              alt="An Anarlog note after a meeting: the meeting list and an editable summary with decisions and follow-ups"
              width={1402}
              height={760}
              className="block h-auto w-full"
            />
          </picture>
        </div>
        <figcaption className="mt-4 flex flex-col gap-1 text-[13px] text-[var(--b-muted)] sm:flex-row sm:justify-between">
          <span>
            A note after the call. Your notes and the transcript, turned into a
            summary you can edit.
          </span>
          <span>Stored in a local file on this Mac.</span>
        </figcaption>
      </figure>
    </section>
  );
}

function Commitments() {
  return (
    <section className="px-5 pt-28 pb-28 md:px-8 md:pt-36">
      <div className="mx-auto max-w-[1120px]">
        <div className="grid gap-6 md:grid-cols-12">
          <h2 className="b-serif text-[34px] leading-[1.08] tracking-[-0.01em] md:col-span-5 md:text-[46px]">
            Private from call to file.
          </h2>
          <p className="text-[17px] leading-[1.65] text-[var(--b-muted)] md:col-span-6 md:col-start-7 md:pt-3">
            Anarlog works quietly from your desktop. It doesn't join your calls,
            push your notes into someone else's cloud, or lock them inside our
            app.
          </p>
        </div>

        <div className="mt-16 space-y-16 md:mt-20 md:space-y-24">
          {commitments.map((item, index) => (
            <article
              key={item.title}
              className="grid items-center gap-7 md:grid-cols-12 md:gap-10"
            >
              <div
                className={[
                  "rounded-[16px] bg-[var(--b-tray)] p-4 md:col-span-7 md:p-8",
                  index % 2 === 1 ? "md:order-2 md:col-start-6" : "",
                ].join(" ")}
              >
                <img
                  src={item.image}
                  alt={item.alt}
                  width={item.width}
                  height={item.height}
                  className="block h-auto w-full rounded-[10px] border border-[var(--b-line)] bg-white"
                />
              </div>
              <div
                className={[
                  "md:col-span-4",
                  index % 2 === 1
                    ? "md:order-1 md:col-start-1"
                    : "md:col-start-9",
                ].join(" ")}
              >
                <h3 className="b-serif text-[26px] leading-[1.15] md:text-[30px]">
                  {item.title}
                </h3>
                <p className="mt-3 text-[16px] leading-[1.65] text-[var(--b-muted)]">
                  {item.body}
                </p>
              </div>
            </article>
          ))}
        </div>
      </div>
    </section>
  );
}
