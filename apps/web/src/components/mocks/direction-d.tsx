import "./mocks.css";

import { Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";

const navLinks = [
  { label: "Security", to: "/security/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Changelog", to: "/changelog/" },
];

const promises = [
  {
    title: "No bot in the call",
    body: "Anarlog records your microphone and system audio from the desktop.",
  },
  {
    title: "A file you own",
    body: "Notes and transcripts live in a local database on your computer.",
  },
  {
    title: "Open source",
    body: "The desktop app is MIT-licensed and public on GitHub.",
  },
];

export function DirectionD() {
  return (
    <div className="mock-d min-h-screen">
      <div className="d-sheet mx-auto min-h-screen max-w-[880px] border-x border-[var(--d-line)]">
        <header className="flex h-16 items-center gap-6 border-b border-[var(--d-line)] px-5 md:px-10">
          <Link to="/" aria-label="Anarlog home" className="shrink-0">
            <AnarlogLogo className="h-5 w-auto" />
          </Link>
          <nav className="ml-auto hidden items-center gap-6 text-[14px] text-[var(--d-muted)] md:flex">
            {navLinks.map((link) => (
              <Link
                key={link.to}
                to={link.to}
                className="hover:text-[var(--d-ink)]"
              >
                {link.label}
              </Link>
            ))}
          </nav>
          <details className="mock-nav-menu relative ml-auto md:hidden">
            <summary className="cursor-pointer text-[14px] text-[var(--d-muted)]">
              Menu
            </summary>
            <div className="absolute top-8 right-0 z-10 flex w-44 flex-col border border-[var(--d-line)] bg-[var(--d-paper)] py-2 text-[14px]">
              {navLinks.map((link) => (
                <Link key={link.to} to={link.to} className="px-4 py-2">
                  {link.label}
                </Link>
              ))}
            </div>
          </details>
          <Link
            to="/download/"
            className="inline-flex h-9 items-center rounded-[6px] border border-[var(--d-ink)] px-4 text-[14px]"
          >
            Download
          </Link>
        </header>

        <main>
          <section className="px-5 pt-14 pb-16 md:px-[104px] md:pt-20">
            <p className="d-serif text-[20px] text-[var(--d-muted)] italic md:text-[22px]">
              To the people who still take notes,
            </p>
            <h1 className="d-serif mt-6 text-[42px] leading-[1.08] tracking-[-0.01em] text-balance md:text-[60px]">
              The AI notepad for private meetings.
            </h1>
            <div className="d-ruled mt-8 flex max-w-[34rem] flex-col gap-[32px]">
              <p className="d-serif text-[18px] leading-[32px] md:text-[19px]">
                Notetaking matters more than note-takers. A note-taker is
                passive. A notepad is something you use. You stay present while
                the room is still alive, and the record stays in software you
                control.
              </p>
              <p className="d-serif text-[18px] leading-[32px] md:text-[19px]">
                Anarlog is our attempt to build that meeting notepad.
              </p>
            </div>
            <p className="mt-8 text-[14px] text-[var(--d-muted)]">
              John Jeong and Artem, who make Anarlog
            </p>
            <div className="mt-10 flex flex-wrap items-center gap-x-6 gap-y-4">
              <Link
                to="/download/"
                className="inline-flex h-11 items-center rounded-[6px] bg-[var(--d-ink)] px-5 text-[15px] text-[var(--d-paper)]"
              >
                Download for Mac
              </Link>
              <Link
                to="/"
                hash="manifesto"
                className="d-serif text-[17px] italic underline decoration-[var(--d-line)] underline-offset-[6px]"
              >
                Read the whole letter
              </Link>
            </div>
          </section>

          <ul className="grid border-t border-[var(--d-line)] md:grid-cols-3">
            {promises.map((item) => (
              <li
                key={item.title}
                className="border-b border-[var(--d-line)] px-5 py-6 md:border-r md:border-b-0 md:px-8 md:last:border-r-0"
              >
                <p className="d-serif text-[18px] italic">{item.title}</p>
                <p className="mt-2 text-[14px] leading-[1.55] text-[var(--d-muted)]">
                  {item.body}
                </p>
              </li>
            ))}
          </ul>
        </main>
      </div>
    </div>
  );
}
