import "./mocks.css";

import { Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";

const navLinks = [
  { label: "Security", to: "/security/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Changelog", to: "/changelog/" },
];

export function DirectionC() {
  return (
    <div className="mock-c min-h-screen">
      <header className="mx-auto flex h-[72px] max-w-[1200px] items-center gap-8 px-5 md:px-10">
        <Link to="/" aria-label="Anarlog home" className="shrink-0">
          <AnarlogLogo className="h-[22px] w-auto" />
        </Link>
        <nav className="hidden items-center gap-7 text-[14px] text-[var(--c-muted)] md:flex">
          {navLinks.map((link) => (
            <Link
              key={link.to}
              to={link.to}
              className="hover:text-[var(--c-ink)]"
            >
              {link.label}
            </Link>
          ))}
        </nav>
        <div className="ml-auto flex items-center gap-5">
          <details className="mock-nav-menu relative md:hidden">
            <summary className="cursor-pointer text-[14px] text-[var(--c-muted)]">
              Menu
            </summary>
            <div className="absolute top-8 right-0 z-10 flex w-44 flex-col rounded-[10px] border border-[var(--c-line)] bg-[var(--c-paper)] py-2 text-[14px]">
              {navLinks.map((link) => (
                <Link key={link.to} to={link.to} className="px-4 py-2">
                  {link.label}
                </Link>
              ))}
            </div>
          </details>
          <Link
            to="/download/"
            className="inline-flex h-9 items-center rounded-full bg-[var(--c-ink)] px-4 text-[14px] text-[var(--c-page)]"
          >
            Download
          </Link>
        </div>
      </header>

      <main className="mx-auto grid max-w-[1200px] gap-14 px-5 pt-12 pb-20 md:px-10 lg:grid-cols-12 lg:items-center lg:gap-12 lg:pt-28">
        <div className="lg:col-span-5">
          <p className="text-[14px] text-[var(--c-muted)]">
            Open source. For Mac, Windows and Linux.
          </p>
          <h1 className="c-serif mt-5 text-[44px] leading-[1.06] tracking-[-0.01em] text-balance md:text-[56px]">
            The AI notepad for private meetings.
          </h1>
          <p className="mt-6 max-w-[30rem] text-[17px] leading-[1.6] text-[var(--c-muted)]">
            Type the few lines that matter during the call. Anarlog transcribes
            from your desktop and fills in the rest. No bot joins, and the notes
            stay on your computer unless you choose otherwise.
          </p>
          <div className="mt-9 flex flex-wrap items-center gap-x-6 gap-y-4">
            <Link
              to="/download/"
              className="inline-flex h-11 items-center gap-2 rounded-full bg-[var(--c-ink)] px-5 text-[15px] text-[var(--c-page)]"
            >
              Download for Mac <span aria-hidden="true">→</span>
            </Link>
            <Link
              to="/"
              hash="manifesto"
              className="text-[15px] text-[var(--c-ink)] underline decoration-[var(--c-line)] underline-offset-[6px]"
            >
              Read the manifesto
            </Link>
          </div>
        </div>

        <figure className="relative lg:col-span-7 lg:pl-6">
          <div className="mb-1 flex items-end justify-end gap-1 pr-[8%]">
            <span className="c-hand text-[28px] leading-none md:text-[32px]">
              no bot. just this button.
            </span>
            <svg
              aria-hidden="true"
              viewBox="0 0 48 48"
              className="mb-[-14px] h-10 w-10 shrink-0 text-[var(--c-ink)]"
              fill="none"
              stroke="currentColor"
              strokeWidth="1.6"
              strokeLinecap="round"
            >
              <path d="M6 10c14 0 26 8 30 30" />
              <path d="M28 33l8 8 5-10" />
            </svg>
          </div>
          <div className="c-window overflow-hidden rounded-[12px] border border-[var(--c-line)]">
            <img
              src="/mocks/app-note-memos-dark.webp"
              alt="An Anarlog note in dark mode: an agenda, notes and two to-dos written during a meeting, with the Record button in the toolbar"
              width={910}
              height={346}
              className="block h-auto w-full"
            />
          </div>
          <figcaption className="mt-4 text-[13px] text-[var(--c-muted)]">
            Anarlog on macOS. Your notes, before the summary.
          </figcaption>
        </figure>
      </main>
    </div>
  );
}
