import { createFileRoute, Link } from "@tanstack/react-router";

import { cn } from "@anlg/utils";

import { AnarlogLogo } from "@/components/anarlog-logo";
import { BookFounderCall } from "@/components/book-founder-call";
import { EnterpriseCtaLink } from "@/components/enterprise-cta-link";
import { PilotPath } from "@/components/pilot-path";
import { SecurityReviewList } from "@/components/security-review-list";
import { SiteFooter } from "@/components/site-footer";
import { useMountEffect } from "@/hooks/useMountEffect";
import { ENTERPRISE_EVENTS } from "@/lib/enterprise";
import { getCanonicalUrl } from "@/lib/seo";
import { proofStatus, shipsToday, shipsWithPartners } from "@/lib/trust-center";
import { useAnalytics } from "@/providers/posthog";

const title = "Enterprise · Anarlog";
const description =
  "Anarlog Enterprise adds organization-wide security, policy, and deployment controls to local-first, bot-free Team workspaces, with a founder-led rollout.";

export const Route = createFileRoute("/enterprise/")({
  component: EnterprisePage,
  head: () => ({
    meta: [
      { title },
      { name: "description", content: description },
      { property: "og:title", content: title },
      { property: "og:description", content: description },
      { property: "og:url", content: getCanonicalUrl("/enterprise") },
      { name: "twitter:title", content: title },
      { name: "twitter:description", content: description },
      { name: "twitter:url", content: getCanonicalUrl("/enterprise") },
    ],
    links: [{ rel: "canonical", href: getCanonicalUrl("/enterprise") }],
  }),
});

const pillarRows = [
  [
    {
      title: "Private by architecture",
      body: "Notes live in local SQLite, and cloud sync is end-to-end encrypted — our servers only ever hold ciphertext.",
      image: "/images/enterprise/private-architecture.webp",
    },
    {
      title: "No bots in your meetings",
      body: "Anarlog listens locally. Nothing joins your calls, and nothing appears in participant lists.",
      image: "/images/enterprise/no-bots.webp",
    },
    {
      title: "Consent on your terms",
      body: "Recording disclosure and consent defaults set once, org-wide — every meeting meets the same bar.",
      image: "/images/enterprise/consent.webp",
    },
  ],
  [
    {
      title: "Admin without surveillance",
      body: "Members, roles, seats, and org-wide policies built on metadata — never on anyone's notes.",
      image: "/images/enterprise/admin.webp",
    },
    {
      title: "Own your data plane",
      body: "Keep notes local, route AI to your EU provider or VPC gateway, and self-host enterprise capture today — with self-hosted sync forthcoming.",
      image: "/images/enterprise/self-host.webp",
    },
  ],
];

function EnterprisePage() {
  const { track } = useAnalytics();

  useMountEffect(() => {
    track(ENTERPRISE_EVENTS.pageViewed, { page: "enterprise" });
  });

  return (
    <main className="min-h-screen bg-white text-[#181613]">
      <div className="mx-auto w-full max-w-[700px] px-5 pt-4 pb-8 md:px-8 md:pt-4 md:pb-12">
        <div className="min-w-0 text-center">
          <section className="pt-10 pb-4 md:pt-12 md:pb-6">
            <Link to="/" aria-label="Anarlog home" className="inline-flex">
              <AnarlogLogo className="h-8 w-auto md:h-9" />
            </Link>
            <h1 className="font-hand mt-12 text-4xl leading-none font-semibold text-[#181613] md:mt-16 md:text-5xl">
              Enterprise meeting memory your company owns
            </h1>
            <p className="mx-auto mt-6 max-w-2xl text-lg leading-8 text-[#4f4940]">
              Enterprise adds org-wide security, policy, and deployment controls
              to Anarlog Pro — built to forward straight to IT, security, and
              legal.
            </p>
            <div className="mt-8 flex flex-col items-center gap-3">
              <BookFounderCall location="hero" page="enterprise" />
              <div className="flex flex-wrap items-center justify-center gap-x-5 gap-y-2">
                <EnterpriseCtaLink
                  to="/security/"
                  cta="security"
                  location="hero"
                  page="enterprise"
                >
                  Read the security page
                </EnterpriseCtaLink>
                <EnterpriseCtaLink
                  to="/eu/"
                  cta="eu"
                  location="hero"
                  page="enterprise"
                >
                  Evaluating in Europe? Read our EU &amp; GDPR guide
                </EnterpriseCtaLink>
              </div>
            </div>
            <p className="mt-3 text-xs text-[#756b5d]">
              30 minutes, directly with the founder. No SDR queue.
            </p>
          </section>

          <section className="pt-12 pb-4 md:pt-16 md:pb-6">
            <h2 className="font-hand text-3xl leading-none font-semibold text-[#756b5d]">
              Why organizations pick Anarlog
            </h2>
            <div className="relative left-1/2 mt-6 w-screen max-w-[1120px] -translate-x-1/2">
              <div className="flex flex-col gap-4 md:gap-8">
                {pillarRows.map((row) => (
                  <div
                    key={row[0].title}
                    className={cn([
                      "grid gap-4 md:flex md:items-start md:gap-0",
                      row.length === 3
                        ? "md:justify-between"
                        : "md:justify-evenly",
                    ])}
                  >
                    {row.map((pillar) => (
                      <div
                        key={pillar.title}
                        className="flex flex-col px-6 py-3 text-center md:w-[31%] md:p-4"
                      >
                        <SketchIcon src={pillar.image} />
                        <h3 className="mt-5 text-base font-medium text-[#4f4940] md:mt-7">
                          {pillar.title}
                        </h3>
                        <p className="mx-auto mt-1 max-w-[17rem] text-sm leading-6 text-[#4f4940]">
                          {pillar.body}
                        </p>
                      </div>
                    ))}
                  </div>
                ))}
              </div>
            </div>
          </section>

          <section className="pt-12 pb-4 md:pt-16 md:pb-6">
            <h2 className="font-hand text-3xl leading-none font-semibold text-[#181613]">
              For IT, security, and legal
            </h2>
            <p className="mx-auto mt-5 max-w-2xl text-base leading-7 text-[#4f4940]">
              The answers below are the same facts we use on questionnaires. The{" "}
              <EnterpriseCtaLink
                to="/security/"
                cta="security"
                location="security_review"
                page="enterprise"
                className="text-base text-[#4f4940]"
              >
                security page
              </EnterpriseCtaLink>{" "}
              has architecture, processors, retention, and the procurement
              packet.
            </p>
            <SecurityReviewList />
            <div className="mt-8 flex flex-col gap-3 text-left text-sm leading-6 text-[#4f4940] md:flex-row md:gap-8">
              <div className="flex-1">
                <h3 className="font-medium text-[#181613]">Ships today</h3>
                <ul className="mt-2 list-disc space-y-1.5 pl-5">
                  {shipsToday.map((item) => (
                    <li key={item}>{item}</li>
                  ))}
                </ul>
              </div>
              <div className="flex-1">
                <h3 className="font-medium text-[#181613]">
                  With early partners
                </h3>
                <ul className="mt-2 list-disc space-y-1.5 pl-5">
                  {shipsWithPartners.map((item) => (
                    <li key={item}>{item}</li>
                  ))}
                </ul>
              </div>
            </div>
          </section>

          <section className="pt-12 pb-4 md:pt-14 md:pb-6">
            <div
              className="flex items-center justify-center pb-4 select-none"
              aria-hidden="true"
            >
              <video
                className="h-24 w-auto md:h-32"
                src="/videos/partner-handshake.webm"
                autoPlay
                loop
                muted
                playsInline
                ref={(el) => {
                  if (
                    el &&
                    window.matchMedia("(prefers-reduced-motion: reduce)")
                      .matches
                  ) {
                    el.pause();
                  }
                }}
              />
            </div>
            <h2 className="font-hand text-3xl leading-none font-semibold text-[#181613]">
              How an evaluation works
            </h2>
            <p className="mx-auto mt-5 max-w-2xl text-base leading-7 text-[#4f4940]">
              {proofStatus.body}
            </p>
            <PilotPath />
          </section>

          <section className="pt-8 pb-20 md:pt-10 md:pb-24">
            <h2 className="font-hand text-3xl leading-none font-semibold text-[#181613]">
              Talk to us
            </h2>
            <p className="mx-auto mt-5 max-w-lg text-base leading-7 text-[#4f4940]">
              Tell us about the team, the data boundary you need, and who on
              security has to sign off. We'll show what works today and what
              lands next.
            </p>
            <div className="mt-8 flex flex-col items-center gap-4">
              <BookFounderCall location="talk" page="enterprise" />
              <EnterpriseCtaLink
                to="/pricing/"
                cta="pricing"
                location="talk"
                page="enterprise"
              >
                Compare plans and pricing
              </EnterpriseCtaLink>
            </div>
          </section>
        </div>
      </div>

      <SiteFooter />
    </main>
  );
}

function SketchIcon({ src }: { src: string }) {
  return (
    <div className="flex h-20 items-center justify-center select-none md:h-28 md:w-full">
      <img
        src={src}
        alt=""
        className="h-16 w-auto object-contain md:h-24"
        draggable={false}
      />
    </div>
  );
}
