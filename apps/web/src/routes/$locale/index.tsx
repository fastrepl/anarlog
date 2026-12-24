import { createFileRoute, Link, notFound } from "@tanstack/react-router";

import { buttonVariants } from "@anlg/ui/components/ui/button";

import { SiteShell } from "@/components/site-shell";
import {
  getCanonicalUrl,
  getFaqPageJsonLd,
  getSoftwareApplicationJsonLd,
  getStructuredDataGraph,
  localeHubs,
} from "@/lib/seo";

const content = {
  de: {
    title: "KI-Notizen für Meetings ohne Bot",
    description:
      "Anarlog erfasst Mikrofon und Systemaudio direkt auf deinem Rechner. Notiere dir die wichtigsten Punkte und erstelle aus deinen Notizen und dem Transkript eine Zusammenfassung, die du bearbeiten kannst.",
    download: "Anarlog herunterladen",
    pricing: "Preise",
    storage: "Wo speichert Anarlog meine Notizen?",
    answer:
      "Deine Notizen und Transkripte liegen in einer lokalen SQLite-Datenbank. Du kannst sie als Markdown exportieren. Die Desktop-App ist Open Source (MIT) und mit Rust und GPUI entwickelt.",
    offline: "Kann ich offline transkribieren?",
    platforms:
      "Ja, die Transkription auf dem Gerät ist nur auf Macs mit Apple Silicon verfügbar. Die Versionen für Windows und Linux sind in der Beta-Phase.",
    region: "Wo werden meine Daten verarbeitet?",
    cloud:
      "Fastrepl betreibt seine Cloud in den USA und bietet keine zertifizierte EU-Cloud an. Für eine rein lokale Verarbeitung nutze lokale Modelle und deaktiviere die Cloud-Funktionen. Alternativ kannst du eigene API-Schlüssel für EU-Endpunkte verwenden oder die Verarbeitung selbst hosten.",
    details: "Datenverarbeitung in der EU (Englisch)",
  },
  fr: {
    title: "Des notes de réunion par IA, sans bot",
    description:
      "Anarlog capte le son du micro et du système directement sur votre ordinateur. Notez les points importants pendant la réunion, puis obtenez un compte rendu modifiable à partir de vos notes et de la transcription.",
    download: "Télécharger Anarlog",
    pricing: "Tarifs",
    storage: "Où sont stockées mes notes ?",
    answer:
      "Vos notes et transcriptions sont enregistrées dans une base SQLite locale. Vous pouvez les exporter en Markdown. L’application de bureau est open source (licence MIT) et développée avec Rust et GPUI.",
    offline: "Puis-je transcrire hors ligne ?",
    platforms:
      "Oui, la transcription sur l’appareil est réservée aux Mac avec puce Apple Silicon. Les versions Windows et Linux sont en bêta.",
    region: "Où mes données sont-elles traitées ?",
    cloud:
      "Fastrepl héberge son cloud aux États-Unis et ne propose pas d’offre cloud certifiée dans l’UE. Pour un traitement entièrement local, utilisez des modèles locaux et désactivez les fonctions cloud. Vous pouvez aussi utiliser vos propres clés API avec des services hébergés dans l’UE ou héberger le traitement vous-même.",
    details: "Traitement des données dans l’UE (en anglais)",
  },
  nl: {
    title: "AI-notulen zonder vergaderbot",
    description:
      "Anarlog neemt het geluid van je microfoon en systeem rechtstreeks op je computer op. Noteer de belangrijkste punten tijdens het gesprek en maak van je notities en het transcript een samenvatting die je zelf kunt bewerken.",
    download: "Anarlog downloaden",
    pricing: "Prijzen",
    storage: "Waar bewaart Anarlog mijn notities?",
    answer:
      "Je notities en transcripties staan in een lokale SQLite-database. Je kunt ze exporteren als Markdown. De desktopapp is open source (MIT-licentie) en gebouwd met Rust en GPUI.",
    offline: "Kan ik offline transcriberen?",
    platforms:
      "Ja, transcriptie op het apparaat zelf werkt alleen op Macs met Apple Silicon. De versies voor Windows en Linux zijn in bèta.",
    region: "Waar worden mijn gegevens verwerkt?",
    cloud:
      "De cloud van Fastrepl draait in de VS. Er is geen gecertificeerde EU-cloudversie. Gebruik lokale modellen en schakel cloudfuncties uit om alles lokaal te verwerken. Je kunt ook je eigen API-sleutels gebruiken voor diensten in de EU of de verwerking zelf hosten.",
    details: "Gegevensverwerking in de EU (Engels)",
  },
  ja: {
    title: "ボット不要のAI議事録アプリ",
    description:
      "Anarlogはパソコンのマイクとシステム音声を直接録音します。会議中に要点を書き留めておくと、メモと文字起こしをもとにAIが要約を作成します。要約は自由に編集できます。",
    download: "Anarlogをダウンロード",
    pricing: "料金プラン",
    storage: "メモはどこに保存されますか？",
    answer:
      "メモと文字起こしは端末内のSQLiteデータベースに保存され、Markdown形式でエクスポートできます。デスクトップアプリはRustとGPUIで開発され、MITライセンスでソースコードを公開しています。",
    offline: "オフラインで文字起こしはできますか？",
    platforms:
      "端末上での文字起こしはApple Silicon搭載のMacでのみ利用できます。Windows版とLinux版はベータ版です。",
    region: "データはどこで処理されますか？",
    cloud:
      "Fastreplのクラウドは米国で運用されており、認証を受けたEU向けクラウドプランはありません。端末内で処理を完結するには、クラウド機能を無効にしてローカルモデルを使用します。ご自身のAPIキーでEU域内のサービスを利用する方法や、自社のサーバーで処理する方法もあります。",
    details: "EU域内でのデータ処理について（英語）",
  },
};

export const Route = createFileRoute("/$locale/")({
  loader: ({ location }) => {
    const hub = localeHubs.find(({ path }) => path === location.pathname);
    if (!hub || hub.locale === "en") throw notFound();
    return hub;
  },
  head: ({ loaderData }) => {
    if (!loaderData) return {};
    const { title: heading, description } = content[loaderData.locale];
    const title = `${heading} · Anarlog`;
    const url = getCanonicalUrl(loaderData.path);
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
      links: [{ rel: "canonical", href: url }],
      scripts: [
        {
          type: "application/ld+json",
          children: JSON.stringify(
            getStructuredDataGraph([
              getSoftwareApplicationJsonLd({ url, description }),
              getFaqPageJsonLd(getQuestions(loaderData.locale)),
            ]),
          ),
        },
      ],
    };
  },
  component: LocalizedHome,
});

function getQuestions(locale: keyof typeof content) {
  const page = content[locale];
  return [
    { question: page.storage, answer: page.answer },
    { question: page.offline, answer: page.platforms },
    { question: page.region, answer: page.cloud },
  ];
}

function LocalizedHome() {
  const { locale } = Route.useLoaderData();
  const page = content[locale];
  return (
    <SiteShell>
      <div className="mx-auto max-w-[700px] px-5 py-16 md:px-8 md:py-24">
        <header className="text-center">
          <h1 className="font-mono text-4xl leading-tight font-semibold text-balance md:text-5xl">
            {page.title}
          </h1>
          <p className="mt-6 text-lg leading-8 text-pretty">
            {page.description}
          </p>
          <div className="mt-8 flex flex-wrap justify-center gap-3">
            <Link to="/download/" className={buttonVariants({ size: "lg" })}>
              {page.download}
            </Link>
            <Link
              to="/pricing/"
              className={buttonVariants({ size: "lg", variant: "outline" })}
            >
              {page.pricing}
            </Link>
          </div>
        </header>
        <div className="divide-border-subtle mt-12 divide-y">
          {getQuestions(locale).map(({ question, answer }) => (
            <section key={question} className="py-6">
              <h2 className="font-mono text-xl font-semibold">{question}</h2>
              <p className="mt-3 text-base leading-7">{answer}</p>
            </section>
          ))}
        </div>
        <Link to="/eu/" className="underline underline-offset-4">
          {page.details}
        </Link>
        <nav className="mt-12 flex flex-wrap justify-center gap-5 text-sm">
          {localeHubs.map((hub) => (
            <a
              key={hub.locale}
              href={hub.path}
              lang={hub.locale}
              hrefLang={hub.locale}
              aria-current={hub.locale === locale ? "page" : undefined}
              className="hover:underline aria-current:font-semibold"
            >
              {hub.name}
            </a>
          ))}
        </nav>
      </div>
    </SiteShell>
  );
}
