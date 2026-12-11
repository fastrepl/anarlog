import { MDXContent } from "@content-collections/mdx/react";
import { Link } from "@tanstack/react-router";
import type { Legal } from "content-collections";
import { useEffect, useRef, useState } from "react";

import { ArrowLeft } from "@anlg/ui/components/icons";
import { cn } from "@anlg/utils";

import { getCanonicalUrl } from "@/lib/seo";

import { mdxComponents } from "./mdx-components";

export function legalHead(doc: Legal, path: "/privacy" | "/terms") {
  const url = getCanonicalUrl(path);

  return {
    links: [{ rel: "canonical", href: url }],
    meta: [
      { title: `${doc.title} — Anarlog` },
      { name: "description", content: doc.summary || doc.title },
      { property: "og:title", content: doc.title },
      { property: "og:description", content: doc.summary || doc.title },
      { property: "og:url", content: url },
    ],
  };
}

export function LegalDocument({ doc }: { doc: Legal }) {
  const article = useRef<HTMLElement>(null);
  const [sections, setSections] = useState<{ id: string; text: string }[]>([]);
  const [active, setActive] = useState(0);
  useEffect(() => {
    const headings = Array.from(
      article.current?.querySelectorAll("h2[id]") ?? [],
    );
    setSections(headings.map((h) => ({ id: h.id, text: h.textContent ?? "" })));
    const update = () => {
      let index = 0;
      for (const [i, h] of headings.entries()) {
        if (h.getBoundingClientRect().top > window.innerHeight * 0.22) break;
        index = i;
      }
      setActive(
        window.scrollY + window.innerHeight >=
          document.documentElement.scrollHeight - 2
          ? headings.length - 1
          : index,
      );
    };
    update();
    window.addEventListener("scroll", update, { passive: true });
    window.addEventListener("resize", update);
    return () => {
      window.removeEventListener("scroll", update);
      window.removeEventListener("resize", update);
    };
  }, [doc.mdx]);
  return (
    <main className="min-h-screen bg-white text-[#181613]">
      {sections.length > 0 && (
        <nav
          aria-label="Document sections"
          className="fixed top-1/2 left-[4vw] z-10 hidden -translate-y-1/2 min-[951px]:block"
        >
          {sections.map(({ id, text }, i) => (
            <a
              key={id}
              href={"#" + id}
              aria-label={text}
              aria-current={active === i ? "location" : undefined}
              className="group relative flex h-[min(26px,5vh)] w-9 items-center rounded-sm"
            >
              <span
                aria-hidden="true"
                className="bg-border group-aria-[current=location]:bg-fg h-0.5 w-3 rounded-full group-hover:w-7 group-focus-visible:w-7 group-aria-[current=location]:w-7"
              />
              <span className="border-border-subtle bg-surface text-fg absolute left-full hidden w-max max-w-72 rounded border px-2 py-1 text-xs shadow-sm group-hover:block group-focus-visible:block">
                {text}
              </span>
            </a>
          ))}
        </nav>
      )}
      <div className="mx-auto w-full max-w-[812px] px-5 py-14 md:px-8 md:py-16">
        <Link
          to="/"
          className="mb-10 inline-flex items-center gap-1 text-sm text-[#756b5d] transition-colors hover:text-[#181613]"
        >
          <ArrowLeft size={14} aria-hidden="true" />
          Home
        </Link>

        <header className="mb-10">
          <h1 className="text-3xl leading-tight font-semibold tracking-[-0.025em] text-[#181613] md:text-4xl">
            {doc.title}
          </h1>
          {doc.summary ? (
            <p className="mt-5 max-w-2xl text-lg leading-8 text-[#4f4940]">
              {doc.summary}
            </p>
          ) : null}
          <time
            dateTime={doc.date}
            className="mt-3 block text-sm text-[#756b5d]"
          >
            Last updated{" "}
            {new Date(doc.date).toLocaleDateString("en-US", {
              month: "long",
              day: "numeric",
              year: "numeric",
            })}
          </time>
        </header>

        <article
          ref={article}
          className={cn([
            "prose prose-lg prose-stone max-w-none",
            "prose-headings:font-serif prose-headings:font-semibold prose-headings:tracking-tight prose-headings:text-[#181613] prose-h2:scroll-mt-6 prose-h2:text-2xl prose-h3:text-xl",
            "prose-p:text-[#4f4940] prose-li:text-[#4f4940] prose-strong:text-[#181613]",
            "prose-a:text-[#181613] prose-a:underline hover:prose-a:text-[#4f4940]",
            "prose-blockquote:rounded-[3px] prose-blockquote:border prose-blockquote:border-[#eadfce] prose-blockquote:bg-[#fffaf0] prose-blockquote:px-6 prose-blockquote:py-1 prose-blockquote:font-normal prose-blockquote:not-italic prose-blockquote:text-[#363029] prose-blockquote:shadow-[0_18px_50px_rgba(68,54,36,0.08)]",
            "[&_blockquote_p]:before:content-none [&_blockquote_p]:after:content-none",
          ])}
        >
          <MDXContent code={doc.mdx} components={mdxComponents} />
        </article>
      </div>
    </main>
  );
}
