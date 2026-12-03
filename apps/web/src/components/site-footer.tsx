import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";

import { openCookiePreferences } from "@/components/cookie-consent-banner";
import { fetchUser } from "@/functions/auth";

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

// The iOS app sells nothing, so pages it opens leave out links to plans and
// to sign-up.
const IOS_HIDDEN_LINKS = ["Pricing", "Enterprise"];

export function SiteFooter({ client }: { client?: "ios" }) {
  const { data: user } = useQuery({
    queryKey: ["auth-user"],
    queryFn: () => fetchUser(),
  });
  const groups = footerGroups.map((group) => ({
    ...group,
    links: group.links.filter(
      (link) => client !== "ios" || !IOS_HIDDEN_LINKS.includes(link.label),
    ),
  }));

  return (
    <footer className="mx-auto flex w-full max-w-6xl flex-col gap-10 px-5 py-10 text-xs text-[#4f4940] sm:flex-row sm:justify-between md:px-8">
      <div className="flex flex-col gap-2.5 self-start">
        <a
          href="https://fastrepl.com"
          target="_blank"
          rel="noopener noreferrer"
          className="inline-flex items-center gap-1.5 text-xs text-[#756b5d] opacity-75 transition-opacity hover:opacity-100"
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
        {user ? (
          <Link
            to="/app/account/"
            search={{ client }}
            reloadDocument
            className="hover:text-fg w-fit"
          >
            Account
          </Link>
        ) : client !== "ios" ? (
          <Link
            to="/auth/"
            search={{ flow: "web" }}
            reloadDocument
            className="hover:text-fg w-fit"
          >
            Get started
          </Link>
        ) : null}
      </div>
      <nav className="grid grid-cols-2 gap-x-12 gap-y-8 sm:grid-cols-4 sm:gap-x-12">
        {groups.map((group) => (
          <div key={group.title} className="flex flex-col gap-2.5">
            <span className="tracking-[0.04em] text-[#756b5d]">
              {group.title}
            </span>
            {group.links.map((link) =>
              "to" in link ? (
                <Link
                  key={link.label}
                  to={link.to}
                  className="hover:text-fg w-fit"
                >
                  {link.label}
                </Link>
              ) : "onClick" in link ? (
                <button
                  key={link.label}
                  type="button"
                  onClick={link.onClick}
                  className="hover:text-fg w-fit cursor-pointer text-left"
                >
                  {link.label}
                </button>
              ) : (
                <a
                  key={link.label}
                  href={link.href}
                  className="hover:text-fg w-fit"
                >
                  {link.label}
                </a>
              ),
            )}
          </div>
        ))}
      </nav>
    </footer>
  );
}
