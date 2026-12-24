import { documentLanguage, landingAlternates } from "../landing-languages";
import {
  getCanonicalUrl,
  getSoftwareApplicationJsonLd,
  getStructuredDataGraph,
} from "../seo";

export const sources = {
  Anarlog: "https://github.com/fastrepl/anarlog",
  Granola: "https://www.granola.ai/security",
  Meetily: "https://github.com/Zackriya-Solutions/meetily",
  Noota: "https://www.noota.io/fr/securite",
  Otter:
    "https://help.otter.ai/hc/en-us/articles/4425393298327-Otter-Notetaker-Overview",
};

export type LandingCopy = {
  title: string;
  description: string;
  headline: string;
  subtitle: string;
  download: string;
  platforms: string;
  example: {
    title: string;
    quote: string;
    nextStep: string;
    task: string;
    saved: string;
  };
  capture: { title: string; body: string };
  privacy: {
    title: string;
    topics: { title: string; body: string }[];
    cloud: string;
  };
  comparison: {
    title: string;
    columns: [string, string, string];
    rows: {
      product: keyof typeof sources;
      label?: string;
      capture: string;
      processing: string;
    }[];
  };
  procurement: {
    title: string;
    languageNote: string;
    pricing: string;
    eu: string;
    security: string;
    enterprise: string;
    contact: string;
  };
  faqTitle: string;
  faqs: { question: string; answer: string }[];
};

export function landingHead(
  path: string,
  { title, description, faqs }: LandingCopy,
) {
  const url = getCanonicalUrl(path);
  return {
    meta: [
      { title },
      { name: "description", content: description },
      { property: "og:title", content: title },
      { property: "og:description", content: description },
      { property: "og:url", content: url },
      { name: "twitter:title", content: title },
      { name: "twitter:description", content: description },
      { name: "twitter:url", content: url },
    ],
    links: [{ rel: "canonical", href: url }, ...landingAlternates],
    scripts: [
      {
        type: "application/ld+json",
        children: JSON.stringify(
          getStructuredDataGraph([
            getSoftwareApplicationJsonLd({ url, description }),
            {
              "@type": "FAQPage",
              inLanguage: documentLanguage(path),
              mainEntity: faqs.map(({ question, answer }) => ({
                "@type": "Question",
                name: question,
                acceptedAnswer: { "@type": "Answer", text: answer },
              })),
            },
          ]),
        ),
      },
    ],
  };
}
