import { Link } from "@tanstack/react-router";

import {
  ArrowUpRight,
  CaretDown,
  CheckCircle,
  DownloadSimple,
  LockSimple,
  Note,
} from "@anlg/ui/components/icons";
import { buttonVariants } from "@anlg/ui/components/ui/button";

import { textActionClassName } from "@/components/controls";
import { Icon } from "@/components/icon";
import { NotebookGrid } from "@/components/notebook-grid";
import { SiteShell } from "@/components/site-shell";
import { BOOK_CALL_URL } from "@/lib/enterprise";
import { simpleIconsGithub } from "@/lib/icons";
import { type LandingCopy, sources } from "@/lib/landing";

function MeetingNote({ example }: { example: LandingCopy["example"] }) {
  return (
    <figure className="relative flex items-center justify-center px-4 py-8 sm:p-10">
      <NotebookGrid className="absolute inset-0" />
      <div className="bg-surface shadow-ring relative w-full max-w-sm rounded-lg p-5 sm:p-7">
        <div className="flex items-center gap-2 font-medium">
          <Note size={20} aria-hidden="true" />
          {example.title}
        </div>
        <blockquote className="border-border text-brand-dark my-6 border-l-2 pl-4 leading-relaxed">
          {example.quote}
        </blockquote>
        <p className="mb-2 text-sm font-medium">{example.nextStep}</p>
        <p className="flex items-start gap-2">
          <CheckCircle
            className="text-brand-dark mt-0.5 shrink-0"
            size={20}
            aria-hidden="true"
          />
          {example.task}
        </p>
        <p className="border-border-subtle text-brand-dark mt-6 flex items-center gap-2 border-t pt-4 text-sm">
          <LockSimple size={16} aria-hidden="true" />
          {example.saved}
        </p>
      </div>
    </figure>
  );
}

const heading = "text-2xl leading-tight text-balance md:text-3xl";

export function LocalizedLanding({ copy }: { copy: LandingCopy }) {
  const { capture, privacy, comparison, procurement } = copy;
  return (
    <SiteShell>
      <div className="mx-auto max-w-6xl px-4 py-6 [overflow-wrap:anywhere] md:px-8 md:py-10">
        <section className="border-fg grid items-center gap-8 rounded-lg border p-4 sm:p-8 lg:grid-cols-2 lg:p-10">
          <div className="py-4">
            <h1 className="text-3xl leading-tight text-balance sm:text-4xl lg:text-5xl [&:lang(ja)]:[word-break:auto-phrase]">
              {copy.headline}
            </h1>
            <p className="text-brand-dark mt-4 text-lg leading-relaxed sm:text-xl">
              {copy.subtitle}
            </p>
            <div className="mt-7 flex flex-wrap gap-3 max-sm:*:grow">
              <Link to="/download/" className={buttonVariants({ size: "lg" })}>
                <DownloadSimple size={18} aria-hidden="true" />
                {copy.download}
              </Link>
              <a
                href={sources.Anarlog}
                className={buttonVariants({ variant: "outline", size: "lg" })}
              >
                <Icon
                  icon={simpleIconsGithub}
                  width={18}
                  height={18}
                  aria-hidden="true"
                />
                GitHub
              </a>
            </div>
            <p className="text-brand-dark mt-4 text-sm">{copy.platforms}</p>
          </div>
          <MeetingNote example={copy.example} />
        </section>

        <div className="mx-auto max-w-3xl space-y-16 py-16 md:space-y-20 md:py-20">
          <section>
            <h2 className={heading}>{capture.title}</h2>
            <p className="text-brand-dark mt-5 text-lg leading-8">
              {capture.body}
            </p>
          </section>

          <section>
            <h2 className={heading}>{privacy.title}</h2>
            <dl className="divide-border mt-5 divide-y">
              {privacy.topics.map(({ title, body }) => (
                <div
                  key={title}
                  className="grid gap-2 py-5 sm:grid-cols-3 sm:gap-6"
                >
                  <dt className="font-medium">{title}</dt>
                  <dd className="text-brand-dark leading-7 sm:col-span-2">
                    {body}
                  </dd>
                </div>
              ))}
            </dl>
            <p className="bg-surface shadow-ring mt-3 rounded-lg p-5 leading-7">
              {privacy.cloud}
            </p>
          </section>

          <section>
            <h2 className={heading}>{comparison.title}</h2>
            <div className="shadow-ring bg-surface mt-6 overflow-hidden rounded-lg">
              <table
                aria-label={comparison.title}
                className="w-full text-left text-sm leading-6"
              >
                <thead className="bg-surface-subtle max-sm:sr-only">
                  <tr>
                    {comparison.columns.map((column) => (
                      <th key={column} scope="col" className="p-4 font-medium">
                        {column}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {comparison.rows.map(
                    ({ product, label, capture, processing }) => (
                      <tr
                        key={product}
                        className="border-border-subtle border-t align-top max-sm:grid max-sm:gap-2 max-sm:p-4"
                      >
                        <th
                          scope="row"
                          className="font-medium sm:min-w-32 sm:p-4"
                        >
                          <a
                            href={sources[product]}
                            className="underline decoration-dotted underline-offset-4"
                          >
                            {label ?? product}
                            <ArrowUpRight
                              className="ml-1 inline"
                              size={14}
                              aria-hidden="true"
                            />
                          </a>
                        </th>
                        <td className="sm:p-4">{capture}</td>
                        <td className="sm:p-4">{processing}</td>
                      </tr>
                    ),
                  )}
                </tbody>
              </table>
            </div>
          </section>

          <section>
            <h2 className={heading}>{procurement.title}</h2>
            <p className="text-brand-dark mt-3 text-base">
              {procurement.languageNote}
            </p>
            <div className="mt-5 flex flex-wrap gap-x-6 gap-y-3 *:underline *:decoration-dotted">
              <Link
                to="/pricing/"
                hrefLang="en"
                className={textActionClassName}
              >
                {procurement.pricing}
              </Link>
              <Link to="/eu/" hrefLang="en" className={textActionClassName}>
                {procurement.eu}
              </Link>
              <Link
                to="/security/"
                hrefLang="en"
                className={textActionClassName}
              >
                {procurement.security}
              </Link>
              <Link
                to="/enterprise/"
                hrefLang="en"
                className={textActionClassName}
              >
                {procurement.enterprise}
              </Link>
              <a
                href={BOOK_CALL_URL}
                hrefLang="en"
                className={textActionClassName}
              >
                {procurement.contact}
                <ArrowUpRight size={14} aria-hidden="true" />
              </a>
            </div>
          </section>

          <section>
            <h2 className={heading}>{copy.faqTitle}</h2>
            <div className="divide-border border-border mt-6 divide-y border-y">
              {copy.faqs.map(({ question, answer }) => (
                <details key={question} className="group">
                  <summary className="flex cursor-pointer list-none items-center justify-between gap-4 py-5 font-medium [&::-webkit-details-marker]:hidden">
                    {question}
                    <CaretDown
                      className="shrink-0 transition-transform group-open:rotate-180"
                      size={18}
                      aria-hidden="true"
                    />
                  </summary>
                  <p className="text-brand-dark pb-5 leading-7">{answer}</p>
                </details>
              ))}
            </div>
          </section>
        </div>
      </div>
    </SiteShell>
  );
}
