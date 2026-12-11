import { Link, useRouterState } from "@tanstack/react-router";
import { useRef, useState } from "react";

import { X } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { AnarlogLogo } from "@/components/anarlog-logo";
import { SiteFooter } from "@/components/site-footer";
import { useMountEffect } from "@/hooks/useMountEffect";

const navLinks = [
  { label: "About", to: "/about/" },
  { label: "Pricing", to: "/pricing/" },
  { label: "Enterprise", to: "/enterprise/" },
  { label: "Blog", to: "/blog/" },
  { label: "Changelog", to: "/changelog/" },
  { label: "Docs", href: "https://docs.anarlog.so" },
] as const;

const paperNoise = `url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='300' height='300'%3E%3Cfilter id='n'%3E%3CfeTurbulence type='fractalNoise' baseFrequency='0.75' numOctaves='4' stitchTiles='stitch'/%3E%3C/filter%3E%3Crect width='100%25' height='100%25' filter='url(%23n)' opacity='1'/%3E%3C/svg%3E")`;

const linkHover =
  "hover:underline hover:decoration-dotted hover:underline-offset-4";

export function SiteShell({
  children,
  className,
  paper = true,
}: {
  children: React.ReactNode;
  className?: string;
  paper?: boolean;
}) {
  const shellRef = useRef<HTMLDivElement>(null);

  // The xl side nav steps aside once the page's [data-shell-hero] block
  // scrolls away; styles.css reveals it again on hover or keyboard focus.
  useMountEffect(() => {
    const shell = shellRef.current;
    const hero = shell?.querySelector("[data-shell-hero]");
    if (!shell || !hero) return;
    const observer = new IntersectionObserver(([entry]) => {
      shell.dataset.heroVisible = String(entry.isIntersecting);
    });
    observer.observe(hero);
    return () => observer.disconnect();
  });

  return (
    <div ref={shellRef} className="text-fg relative flex min-h-screen flex-col">
      {paper ? <PaperWash /> : null}
      <MobileBar />
      <div className="h-14 xl:hidden" />
      <div className="relative mx-auto flex w-full max-w-[1800px] flex-1">
        <SideNav />
        <main className={cn(["@container min-w-0 flex-1", className])}>
          {children}
        </main>
      </div>
      <SiteFooter />
    </div>
  );
}

function PaperWash() {
  return (
    <>
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-x-0 top-0 h-[180vh]"
        style={{
          background:
            "linear-gradient(to bottom, var(--brand-yellow), transparent)",
        }}
      />
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-x-0 top-0 h-[180vh] opacity-30"
        style={{
          backgroundImage: paperNoise,
          maskImage: "linear-gradient(to bottom, black, transparent)",
          WebkitMaskImage: "linear-gradient(to bottom, black, transparent)",
        }}
      />
    </>
  );
}

function isActive(pathname: string, to: string) {
  return pathname.startsWith(to.replace(/\/$/, ""));
}

function NavLink({
  link,
  className,
  onClick,
}: {
  link: (typeof navLinks)[number];
  className: string;
  onClick?: () => void;
}) {
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  });

  if ("href" in link) {
    return (
      <a href={link.href} onClick={onClick} className={className}>
        {link.label}
      </a>
    );
  }

  return (
    <Link
      to={link.to}
      onClick={onClick}
      className={cn([
        className,
        isActive(pathname, link.to) &&
          "underline decoration-dotted underline-offset-4",
      ])}
    >
      {link.label}
    </Link>
  );
}

function SideNav() {
  return (
    <aside
      data-site-nav
      className="wide:w-[160px] pointer-events-none relative z-20 hidden w-[120px] shrink-0 xl:block"
    >
      <div
        aria-hidden="true"
        className="site-nav-zone pointer-events-auto absolute inset-y-0 left-0 w-7"
      />
      <div className="site-nav-panel pointer-events-auto sticky top-0 flex flex-col px-4">
        <div className="pt-12 pb-4">
          <Link to="/" aria-label="Anarlog home" className="inline-flex">
            <AnarlogLogo className="wide:h-8 h-6 w-auto transition-transform duration-75 hover:scale-105" />
          </Link>
        </div>
        <nav className="flex flex-col gap-1 pt-4">
          {navLinks.map((link) => (
            <NavLink
              key={link.label}
              link={link}
              className={cn(["text-fg w-fit py-1 text-base", linkHover])}
            />
          ))}
        </nav>
      </div>
    </aside>
  );
}

function MobileBar() {
  const [open, setOpen] = useState(false);
  const close = () => setOpen(false);

  return (
    <>
      <header className="fixed inset-x-0 top-0 z-50 border-b border-neutral-100 bg-white/80 backdrop-blur-xs xl:hidden">
        <div className="mx-auto flex h-14 max-w-6xl items-center justify-between gap-6 px-4">
          <Link to="/" aria-label="Anarlog home" className="inline-flex">
            <AnarlogLogo className="h-6 w-auto" />
          </Link>
          <nav className="hidden flex-1 items-center gap-6 md:flex">
            {navLinks.map((link) => (
              <NavLink
                key={link.label}
                link={link}
                className={cn([
                  "text-sm text-neutral-600 transition-colors hover:text-neutral-800",
                  linkHover,
                ])}
              />
            ))}
          </nav>
          <div className="flex items-center gap-3">
            <Link
              to="/download/"
              className="flex h-8 items-center rounded-full bg-linear-to-t from-stone-600 to-stone-500 px-4 text-sm text-white shadow-md transition-transform active:scale-[98%]"
            >
              Download
            </Link>
            <button
              type="button"
              onClick={() => setOpen(!open)}
              aria-label={open ? "Close menu" : "Open menu"}
              aria-expanded={open}
              className="flex h-8 items-center rounded-full bg-linear-to-t from-neutral-200 to-neutral-100 px-3 text-neutral-600 shadow-xs transition-transform active:scale-[98%] md:hidden"
            >
              {open ? (
                <X size={16} />
              ) : (
                <svg
                  width="16"
                  height="16"
                  viewBox="0 0 16 16"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="1.5"
                  strokeLinecap="round"
                  aria-hidden="true"
                >
                  <path d="M2.5 4h11M2.5 8h11M2.5 12h11" />
                </svg>
              )}
            </button>
          </div>
        </div>
      </header>
      {open ? (
        <>
          <div
            className="fixed inset-0 z-40 md:hidden"
            onClick={close}
            aria-hidden="true"
          />
          <div className="fixed inset-x-0 top-14 z-50 max-h-[calc(100vh-56px)] overflow-y-auto border-b border-neutral-100 bg-white/80 shadow-lg backdrop-blur-xs md:hidden">
            <nav className="flex flex-col gap-6 px-4 py-6">
              <div className="flex flex-col gap-4">
                {navLinks.map((link) => (
                  <NavLink
                    key={link.label}
                    link={link}
                    onClick={close}
                    className={cn([
                      "block text-base text-neutral-700 transition-colors hover:text-neutral-900",
                      linkHover,
                    ])}
                  />
                ))}
              </div>
              <Link
                to="/download/"
                onClick={close}
                className="block w-full rounded-full bg-linear-to-t from-stone-600 to-stone-500 px-4 py-3 text-center text-sm text-white shadow-md"
              >
                Download
              </Link>
            </nav>
          </div>
        </>
      ) : null}
    </>
  );
}
