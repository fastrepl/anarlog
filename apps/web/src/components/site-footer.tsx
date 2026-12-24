import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";

import { Globe } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { AnarlogLogo } from "@/components/anarlog-logo";
import { openCookiePreferences } from "@/components/cookie-consent-banner";
import { fetchUser } from "@/functions/auth";
import { landingLanguages } from "@/lib/landing-languages";

const linkClass =
  "text-brand-dark hover:text-fg w-fit text-sm hover:underline hover:decoration-dotted hover:underline-offset-4";

const footerGroups = [
  {
    title: "Product",
    links: [
      { label: "Download", to: "/download/" },
      { label: "Pricing", to: "/pricing/" },
      { label: "Enterprise", to: "/enterprise/" },
    ],
  },
  {
    title: "Resources",
    links: [
      { label: "About", to: "/about/" },
      { label: "Blog", to: "/blog/" },
      { label: "Transcription guides", to: "/guides/transcription/" },
      { label: "Changelog", to: "/changelog/" },
      { label: "Docs", href: "https://docs.anarlog.so" },
    ],
  },
  {
    title: "Community",
    links: [
      { label: "GitHub", href: "https://github.com/fastrepl/anarlog" },
      { label: "X", href: "https://x.com/anarlogapp" },
      { label: "LinkedIn", href: "https://www.linkedin.com/company/anarlog/" },
      { label: "Discord", href: "https://discord.gg/Vk882WS3gF" },
      { label: "Reddit", href: "https://www.reddit.com/r/anarlog/" },
    ],
  },
  {
    title: "Legal",
    links: [
      { label: "Security", to: "/security/" },
      { label: "EU & GDPR", to: "/eu/" },
      { label: "Privacy", to: "/privacy/" },
      { label: "Terms", to: "/terms/" },
      { label: "Cookie settings", onClick: openCookiePreferences },
    ],
  },
];

export function SiteFooter({
  client,
  linksClassName,
}: {
  client?: "ios";
  linksClassName?: string;
}) {
  const { data: user } = useQuery({
    queryKey: ["auth-user"],
    queryFn: () => fetchUser(),
  });
  const groups =
    client === "ios"
      ? footerGroups.filter((group) => group.title !== "Product")
      : footerGroups;

  return (
    <footer lang="en" className="relative overflow-hidden">
      <div
        aria-hidden="true"
        className="pointer-events-none absolute inset-0"
        style={{
          background:
            "linear-gradient(to bottom, transparent, var(--brand-yellow))",
        }}
      />
      <div className={cn(["relative", linksClassName])}>
        <div className="mx-auto flex w-full max-w-6xl flex-col gap-12 px-4 pt-12 md:px-8 lg:flex-row lg:pt-16">
          <div className="flex flex-col items-start gap-4 text-sm lg:flex-1">
            {user ? (
              <Link
                to="/app/account/"
                search={{ client }}
                reloadDocument
                className={linkClass}
              >
                Account
              </Link>
            ) : client !== "ios" ? (
              <Link
                to="/auth/"
                search={{ flow: "web" }}
                reloadDocument
                className={linkClass}
              >
                Get started
              </Link>
            ) : null}
            <a
              href="https://fastrepl.com"
              target="_blank"
              rel="noopener noreferrer"
              className="inline-flex items-center gap-1.5 text-xs opacity-50 transition-opacity hover:opacity-100"
            >
              <img
                src="/icons/fastrepl.svg"
                alt="Fastrepl"
                width={4261}
                height={1242}
                className="h-4 w-auto"
              />
              <span>© 2026</span>
            </a>
          </div>
          <nav className="grid grid-cols-2 gap-8 sm:grid-cols-4 lg:shrink-0 lg:gap-x-12">
            {groups.map((group) => (
              <div key={group.title} className="flex flex-col gap-3">
                <span className="text-fg mb-1 font-mono text-sm font-semibold">
                  {group.title}
                </span>
                {group.links.map((link) =>
                  "to" in link ? (
                    <Link key={link.label} to={link.to} className={linkClass}>
                      {link.label}
                    </Link>
                  ) : "onClick" in link ? (
                    <button
                      key={link.label}
                      type="button"
                      onClick={link.onClick}
                      className={cn([linkClass, "cursor-pointer text-left"])}
                    >
                      {link.label}
                    </button>
                  ) : (
                    <a key={link.label} href={link.href} className={linkClass}>
                      {link.label}
                    </a>
                  ),
                )}
              </div>
            ))}
          </nav>
        </div>
        <nav
          aria-label="Language"
          className="text-brand-dark mx-auto flex max-w-6xl flex-wrap items-center gap-x-4 gap-y-2 px-4 pt-10 md:px-8"
        >
          <Globe size={16} aria-hidden="true" />
          {landingLanguages.map(({ lang, label, path }) => (
            <Link
              key={lang}
              to={path}
              lang={lang}
              hrefLang={lang}
              activeOptions={{ exact: true }}
              activeProps={{
                className: "font-semibold underline underline-offset-4",
              }}
              className={linkClass}
            >
              {label}
            </Link>
          ))}
        </nav>
      </div>
      <div className="relative mx-auto w-full max-w-6xl px-4 pt-12 pb-4 md:px-8 md:pt-16 md:pb-6">
        {client === "ios" ? (
          <AnarlogLogo className="h-auto w-full opacity-15" />
        ) : (
          <Link to="/" aria-label="Anarlog home" className="group block">
            <AnarlogLogo className="h-auto w-full opacity-15 transition-opacity group-hover:opacity-25 group-focus-visible:opacity-25" />
          </Link>
        )}
      </div>
    </footer>
  );
}
