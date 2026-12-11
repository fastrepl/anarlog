import "./mocks.css";

import { Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";

const navLinks = [
  { label: "Security", to: "/security/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Changelog", to: "/changelog/" },
];

export function DirectionE() {
  return (
    <div className="mock-e e-grid min-h-screen">
      <header className="mx-auto flex h-[72px] max-w-[1240px] items-center gap-8 px-5 md:px-10">
        <Link to="/" aria-label="Anarlog home" className="shrink-0">
          <AnarlogLogo className="h-[22px] w-auto" />
        </Link>
        <nav className="ml-auto hidden items-center gap-7 text-[14px] text-[var(--e-muted)] md:flex">
          {navLinks.map((link) => (
            <Link
              key={link.to}
              to={link.to}
              className="hover:text-[var(--e-ink)]"
            >
              {link.label}
            </Link>
          ))}
        </nav>
        <details className="mock-nav-menu relative ml-auto md:hidden">
          <summary className="cursor-pointer text-[14px] text-[var(--e-muted)]">
            Menu
          </summary>
          <div className="absolute top-8 right-0 z-10 flex w-44 flex-col border border-[var(--e-line)] bg-white py-2 text-[14px]">
            {navLinks.map((link) => (
              <Link key={link.to} to={link.to} className="px-4 py-2">
                {link.label}
              </Link>
            ))}
          </div>
        </details>
        <Link
          to="/download/"
          className="inline-flex h-9 items-center bg-[var(--e-ink)] px-4 text-[14px] text-white"
        >
          Download
        </Link>
      </header>

      <main className="mx-auto max-w-[1240px] px-5 pt-10 pb-20 md:px-10 md:pt-16">
        <h1 className="e-serif max-w-[15ch] text-[50px] leading-[1] tracking-[-0.02em] md:text-[104px] md:leading-[0.98]">
          The AI notepad for <span className="e-serif e-mark">private</span>{" "}
          meetings.
        </h1>

        <div className="mt-10 grid gap-12 md:mt-14 lg:grid-cols-12 lg:gap-10">
          <div className="lg:col-span-4">
            <p className="max-w-[26rem] text-[17px] leading-[1.6] text-[var(--e-muted)]">
              Anarlog transcribes from your desktop while you write, then turns
              your notes and the transcript into a summary you can edit. No bot
              joins the call.
            </p>
            <div className="mt-8 flex flex-wrap items-center gap-x-6 gap-y-4">
              <Link
                to="/download/"
                className="inline-flex h-11 items-center bg-[var(--e-ink)] px-5 text-[15px] text-white"
              >
                Download for Mac
              </Link>
              <a
                href="https://github.com/fastrepl/anarlog"
                className="text-[15px] underline decoration-[var(--e-line)] underline-offset-[6px]"
              >
                Read the source
              </a>
            </div>
          </div>

          <div className="relative flex flex-col gap-8 lg:col-span-8 lg:block lg:h-[420px]">
            <figure className="e-clip lg:absolute lg:top-0 lg:left-0 lg:w-[62%] lg:-rotate-[1.2deg]">
              <img
                src="/mocks/app-live-transcript.webp"
                alt="Anarlog transcribing a live meeting, with speaker labels and the Stop button"
                width={1400}
                height={660}
                className="block h-auto w-full border border-[var(--e-line)] bg-white"
              />
              <figcaption className="e-serif mt-2 text-[15px] text-[var(--e-muted)] italic">
                During the call: transcribed on your desktop.
              </figcaption>
            </figure>
            <figure className="e-clip lg:absolute lg:top-[120px] lg:right-0 lg:w-[52%] lg:rotate-[1deg]">
              <img
                src="/mocks/app-note-summary-pane.webp"
                alt="An Anarlog summary with decisions and follow-ups"
                width={1402}
                height={760}
                className="block h-auto w-full border border-[var(--e-line)] bg-white"
              />
              <figcaption className="e-serif mt-2 text-[15px] text-[var(--e-muted)] italic">
                After the call: a summary you can edit.
              </figcaption>
            </figure>
          </div>
        </div>
      </main>
    </div>
  );
}
