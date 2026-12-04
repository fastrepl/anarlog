import { createFileRoute, Link } from "@tanstack/react-router";

import { AnarlogLogo } from "@/components/anarlog-logo";
import { BookFounderCall } from "@/components/book-founder-call";
import { EnterpriseCtaLink } from "@/components/enterprise-cta-link";
import { PilotPath } from "@/components/pilot-path";
import { SiteFooter } from "@/components/site-footer";
import { useAnalytics } from "@/hooks/use-posthog";
import { useMountEffect } from "@/hooks/useMountEffect";
import { ENTERPRISE_EVENTS, PROCUREMENT_EMAIL } from "@/lib/enterprise";
import { getCanonicalUrl } from "@/lib/seo";
import {
  certificationStatus,
  contractualDocs,
  euDeploymentModes,
  euGovernancePoints,
  euProcurementLinks,
  proofStatus,
} from "@/lib/trust-center";

const title = "EU & GDPR · Anarlog";
const description =
  "Open-source, local-first AI meeting notes for European organizations — zero Fastrepl cloud processors in Local-Only or EU BYOK mode, lockable zero audio retention, and customer-hosted capture.";

export const Route = createFileRoute("/eu/")({
  component: EuPage,
  head: () => ({
    meta: [
      { title },
      { name: "description", content: description },
      { property: "og:title", content: title },
      { property: "og:description", content: description },
      { property: "og:url", content: getCanonicalUrl("/eu") },
      { name: "twitter:title", content: title },
      { name: "twitter:description", content: description },
      { name: "twitter:url", content: getCanonicalUrl("/eu") },
    ],
    links: [{ rel: "canonical", href: getCanonicalUrl("/eu") }],
  }),
});

function EuPage() {
  const { track } = useAnalytics();

  useMountEffect(() => {
    track(ENTERPRISE_EVENTS.euPageViewed, { page: "eu" });
  });

  return (
    <main className="bg-surface text-fg min-h-screen">
      <div className="mx-auto w-full max-w-[700px] px-5 pt-4 pb-8 md:px-8 md:pt-4 md:pb-12">
        <div className="min-w-0">
          <section className="pt-10 pb-4 text-center md:pt-12 md:pb-6">
            <Link to="/" aria-label="Anarlog home" className="inline-flex">
              <AnarlogLogo className="h-8 w-auto md:h-9" />
            </Link>
            <h1 className="font-hand text-fg mt-12 text-4xl leading-none font-semibold md:mt-16 md:text-5xl">
              Open-source, local-first meeting notes for European teams
            </h1>
            <p className="text-fg-secondary mx-auto mt-6 max-w-2xl text-lg leading-8">
              Instead of asking your Data Protection Officer to trust another US
              cloud archive, Anarlog keeps notes in local SQLite, transcribes 25
              European languages on-device, and lets you lock telemetry, cloud
              sync, and audio retention off across your fleet.
            </p>
            <div className="mt-8 flex flex-col items-center gap-3">
              <BookFounderCall location="hero" page="eu" />
              <div className="flex flex-wrap items-center justify-center gap-x-5 gap-y-2">
                <EnterpriseCtaLink
                  to="/security/"
                  cta="security"
                  location="hero"
                  page="eu"
                >
                  Security packet
                </EnterpriseCtaLink>
                <EnterpriseCtaLink
                  href="https://docs.anarlog.so/enterprise/eu-gdpr-packet"
                  cta="docs"
                  location="hero"
                  page="eu"
                >
                  DPIA &amp; Works Council guide
                </EnterpriseCtaLink>
              </div>
            </div>
            <p className="text-fg-secondary mt-3 text-xs">
              MIT-licensed client. Source-visible enterprise controls. No
              meeting bots.
            </p>
          </section>

          <section className="pt-10 pb-4 md:pt-12">
            <h2 className="font-hand text-fg text-3xl leading-none font-semibold">
              Where your data goes, by deployment mode
            </h2>
            <p className="text-fg-secondary mt-5 text-base leading-7">
              For EU accounts using the Anarlog desktop app, audio is
              transcribed and AI notes are generated in the EU, on our
              providers' EU infrastructure. Your account, billing and
              end-to-end-encrypted sync data are hosted in the US. Notes you
              share by link or publish to the Cloud API are stored in the US.
              Other Fastrepl-operated cloud services run in the United States,
              and we do not offer a certified EU cloud SKU today. European teams
              that require zero US data transfer choose Local-Only, EU BYOK /
              internal gateway, or customer-hosted capture.
            </p>
            <div className="relative left-1/2 mt-6 w-screen max-w-[1040px] -translate-x-1/2 px-5 md:px-8">
              <div className="border-border-subtle overflow-x-auto border">
                <table className="w-full min-w-[46rem] border-collapse text-left text-sm">
                  <thead>
                    <tr className="border-border-subtle bg-surface-subtle text-fg-secondary border-b">
                      <th className="px-4 py-3 font-medium">Mode</th>
                      <th className="px-4 py-3 font-medium">Where data goes</th>
                      <th className="px-4 py-3 font-medium">
                        Fastrepl subprocessors
                      </th>
                      <th className="px-4 py-3 font-medium">Best for</th>
                    </tr>
                  </thead>
                  <tbody>
                    {euDeploymentModes.map((row) => (
                      <tr
                        key={row.mode}
                        className="border-border-subtle border-b last:border-b-0"
                      >
                        <td className="text-fg px-4 py-3 align-top font-medium">
                          {row.mode}
                        </td>
                        <td className="text-fg-secondary px-4 py-3 align-top">
                          {row.whereDataGoes}
                        </td>
                        <td className="text-fg-secondary px-4 py-3 align-top">
                          {row.fastreplSubprocessors}
                        </td>
                        <td className="text-fg-secondary px-4 py-3 align-top">
                          {row.bestFor}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          </section>

          <section className="pt-10 pb-4 md:pt-12">
            <h2 className="font-hand text-fg text-3xl leading-none font-semibold">
              Built for GDPR, DPOs, and works councils
            </h2>
            <ol className="mt-8 flex flex-col gap-4">
              {euGovernancePoints.map((point, index) => (
                <li
                  key={point.title}
                  className="border-border-subtle bg-surface-subtle border px-5 py-4"
                >
                  <p className="text-fg-secondary text-xs tracking-[0.04em]">
                    {String(index + 1).padStart(2, "0")}
                  </p>
                  <h3 className="text-fg mt-1 text-base font-medium">
                    {point.title}
                  </h3>
                  <p className="text-fg-secondary mt-1 text-sm leading-6">
                    {point.body}
                  </p>
                </li>
              ))}
            </ol>
          </section>

          <section className="pt-10 pb-4 md:pt-12">
            <h2 className="font-hand text-fg text-3xl leading-none font-semibold">
              ISO 27001, contracts, and DPO packet
            </h2>
            <p className="text-fg-secondary mt-5 text-base leading-7">
              {certificationStatus.planned}{" "}
              {certificationStatus.hostedTrustCenter}
            </p>
            <ul className="divide-border-subtle mt-6 divide-y text-sm">
              {contractualDocs.map((doc) => (
                <li
                  key={doc.label}
                  className="flex flex-col gap-1 py-3 sm:flex-row sm:items-baseline sm:justify-between sm:gap-6"
                >
                  {doc.href.startsWith("/") ? (
                    <EnterpriseCtaLink
                      to={doc.href as "/privacy/" | "/terms/"}
                      cta={doc.href.includes("privacy") ? "privacy" : "terms"}
                      location="packet"
                      page="eu"
                      className="text-fg text-base font-medium"
                    >
                      {doc.label}
                    </EnterpriseCtaLink>
                  ) : (
                    <EnterpriseCtaLink
                      href={doc.href}
                      cta="dpa"
                      location="packet"
                      page="eu"
                      className="text-fg text-base font-medium"
                    >
                      {doc.label}
                    </EnterpriseCtaLink>
                  )}
                  <span className="text-fg-secondary">{doc.note}</span>
                </li>
              ))}
              {euProcurementLinks.map((item) => (
                <li
                  key={item.label}
                  className="flex flex-col gap-1 py-3 sm:flex-row sm:items-baseline sm:justify-between sm:gap-6"
                >
                  <EnterpriseCtaLink
                    href={item.href}
                    cta="docs"
                    location="packet"
                    page="eu"
                    className="text-fg text-base font-medium"
                  >
                    {item.label}
                  </EnterpriseCtaLink>
                  <span className="text-fg-secondary">{item.note}</span>
                </li>
              ))}
            </ul>
          </section>

          <section className="pt-10 pb-4 md:pt-12">
            <h2 className="font-hand text-fg text-3xl leading-none font-semibold">
              How a European pilot works
            </h2>
            <p className="text-fg-secondary mt-5 text-base leading-7">
              {proofStatus.body}
            </p>
            <PilotPath />
          </section>

          <section className="pt-10 pb-20 text-center md:pt-12 md:pb-24">
            <h2 className="font-hand text-fg text-3xl leading-none font-semibold">
              Loop in your DPO or security lead
            </h2>
            <p className="text-fg-secondary mx-auto mt-5 max-w-lg text-base leading-7">
              Book a 30-minute architecture call with the founder, or email{" "}
              {PROCUREMENT_EMAIL} for our Standard DPA with EU SCCs and a scoped
              zero-cloud pilot.
            </p>
            <div className="mt-8 flex flex-col items-center gap-4">
              <BookFounderCall location="talk" page="eu" />
              <EnterpriseCtaLink
                to="/enterprise/"
                cta="enterprise"
                location="talk"
                page="eu"
              >
                Explore Anarlog Enterprise
              </EnterpriseCtaLink>
            </div>
          </section>
        </div>
      </div>

      <SiteFooter />
    </main>
  );
}
