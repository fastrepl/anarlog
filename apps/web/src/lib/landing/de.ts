import type { LandingCopy } from "./index";

export const de: LandingCopy = {
  title: "KI-Meeting-Protokolle ohne Bot, lokal gespeichert | Anarlog",
  description:
    "Mit Anarlog, der Open-Source-Alternative zu Granola, protokollieren Sie Meetings ohne Bot und speichern Ihre Notizen lokal in SQLite.",
  headline: "Lokale KI-Meeting-Notizen ohne Meeting-Bot",
  subtitle:
    "Anarlog speichert Ihre Notizen lokal in SQLite. Auf einem Mac mit Apple Silicon transkribieren Sie Gespräche live auf dem Gerät. Unter Windows und Linux übernimmt das ein Whisper-Modell nach der Aufnahme, ebenfalls lokal.",
  download: "Anarlog herunterladen",
  platforms: "macOS · Windows und Linux in der Beta",
  example: {
    title: "Projektbesprechung",
    quote: "„Ich schicke Ihnen den überarbeiteten Entwurf bis Freitag.“",
    nextStep: "Nächster Schritt",
    task: "Lea schickt den neuen Entwurf bis Freitag ans Team.",
    saved: "Auf diesem Gerät gespeichert",
  },
  capture: {
    title: "Mitschreiben, ohne einen Bot einzuladen",
    body: "Sie starten die Aufnahme selbst. Anarlog erfasst Ihr Mikrofon und den Systemton direkt am Rechner. In der Teilnehmerliste von Teams, Zoom oder Google Meet taucht kein zusätzlicher Gast auf. Sie halten Stichpunkte fest und können später im Transkript nachlesen, wer welche Aufgabe übernommen hat. Informieren Sie alle Beteiligten vorab und holen Sie die nötigen Einwilligungen ein.",
  },
  privacy: {
    title: "Datenschutz und digitale Souveränität im DACH-Raum",
    topics: [
      {
        title: "Nur auf dem Gerät",
        body: "Anarlog speichert Notizen in einer lokalen SQLite-Datenbank. Die Live-Transkription auf dem Gerät erfordert einen Mac mit Apple Silicon. Whisper-Modelle transkribieren nach der Aufnahme auch unter Windows und Linux lokal. Für einen rein lokalen Ablauf nutzen Sie auch für Zusammenfassungen ein lokales Modell, verzichten auf die Websuche im Chat und lassen Cloud-Sync und Freigaben ausgeschaltet.",
      },
      {
        title: "DSGVO und Schweizer DSG",
        body: "Klären Sie in Deutschland und Österreich nach der DSGVO (GDPR), wofür Sie Gespräche aufzeichnen, auf welcher Rechtsgrundlage und wie lange Sie die Daten aufbewahren. In der Schweiz gilt das Datenschutzgesetz (DSG, englisch FADP). Prüfen Sie auch, wer auf Protokolle zugreifen darf.",
      },
      {
        title: "Betriebsrat",
        body: "Beziehen Sie in Deutschland den Betriebsrat früh ein. Prüfen Sie die Mitbestimmung nach § 87 Abs. 1 Nr. 6 BetrVG, wenn sich das Werkzeug zur Leistungs- oder Verhaltenskontrolle eignet. Regeln Sie etwa in einer Betriebsvereinbarung, welche Auswertungen ausgeschlossen sind.",
      },
      {
        title: "Eigene API-Schlüssel in der EU (BYOK)",
        body: "Für mehr technologische Souveränität in der EU können Sie etwa Mistral oder Scaleway für Zusammenfassungen und Gladia oder Speechmatics EU für die Transkription wählen. Der EU-Endpunkt für die Stapelverarbeitung bei Speechmatics lautet eu1.asr.api.speechmatics.com. Prüfen Sie Region, Vertrag und Löschfristen des jeweiligen Dienstes.",
      },
    ],
    cloud:
      "Fastrepl betreibt seine Cloud in den USA und bietet keine zertifizierte EU-Cloud an. Wenn Gesprächsdaten in der EU bleiben müssen, arbeiten Sie rein lokal, wählen Sie geprüfte EU-Endpunkte oder betreiben Sie die Erfassungsinfrastruktur selbst.",
  },
  comparison: {
    title: "Meeting-Tools im Vergleich",
    columns: ["Tool und Quelle", "Aufnahme", "Verarbeitung"],
    rows: [
      {
        product: "Anarlog",
        capture: "Mikrofon und Systemton, ohne Bot",
        processing:
          "Notizen lokal in SQLite. Transkription auf dem Gerät, über einen Anbieter Ihrer Wahl oder optional über die US-Cloud von Fastrepl",
      },
      {
        product: "Granola",
        capture: "Geräteaudio, ohne Bot",
        processing: "Externe Transkription, Notizen in der US-Cloud",
      },
      {
        product: "Meetily",
        capture: "Desktop-App, ohne Bot",
        processing: "Lokale Transkription und Zusammenfassung möglich",
      },
      {
        product: "Otter",
        label: "Bot-Tools wie Otter Notetaker",
        capture: "Ein Bot nimmt am Gespräch teil",
        processing: "Live-Transkript und Zusammenfassung in Otter",
      },
    ],
  },
  procurement: {
    title: "Anarlog in Ihrem Unternehmen einsetzen",
    languageNote: "Die folgenden Seiten sind derzeit auf Englisch verfügbar.",
    pricing: "Preise",
    eu: "EU und DSGVO",
    security: "Datensicherheit",
    enterprise: "Angebot für Unternehmen",
    contact: "Beratungsgespräch vereinbaren",
  },
  faqTitle: "Häufige Fragen",
  faqs: [
    {
      question: "Ist der Einsatz von Anarlog automatisch DSGVO-konform?",
      answer:
        "Nein. Lokale Verarbeitung kann die Weitergabe von Daten begrenzen. Sie müssen trotzdem Rechtsgrundlage, Informationspflichten, Zugriffsrechte und Löschfristen für Ihren konkreten Einsatz klären.",
    },
    {
      question: "Müssen alle Teilnehmenden der Aufnahme zustimmen?",
      answer:
        "Holen Sie vor der Aufnahme die Zustimmung aller Teilnehmenden ein. In Deutschland ist es nach § 201 StGB strafbar, das nicht öffentlich gesprochene Wort einer anderen Person unbefugt aufzunehmen. Das gilt auch für Aufnahmen ohne Bot.",
    },
    {
      question: "Wie kann ich auf dem Mac offline transkribieren?",
      answer:
        "Laden Sie auf einem Mac mit Apple Silicon vorab ein passendes Sprachmodell herunter und wählen Sie es für die Transkription aus. Für eine Zusammenfassung ohne Internet benötigen Sie zusätzlich ein lokales Textmodell.",
    },
    {
      question: "Funktioniert Anarlog auch unter Windows und Linux?",
      answer:
        "Ja, beide Versionen sind in der Beta. Notizen liegen lokal, und Whisper-Modelle transkribieren nach der Aufnahme auf dem Gerät. Für eine Live-Transkription benötigen Sie dort einen externen Dienst oder einen eigenen kompatiblen Server.",
    },
    {
      question: "Welche Daten erhält mein BYOK-Anbieter?",
      answer:
        "Ein Transkriptionsdienst erhält Audiodaten. Für Zusammenfassungen geht Text wie das Transkript oder Ihre Mitschrift an das gewählte Modell. Sie können beide Dienste getrennt konfigurieren.",
    },
    {
      question: "Was kann ich dem Betriebsrat vor der Einführung zeigen?",
      answer:
        "Zeigen Sie an einem Testgespräch, wie die Aufnahme startet und endet, wo das Protokoll liegt und wann die Audiodatei gelöscht wird. Dokumentieren Sie auch, welche externen Dienste aktiviert sind.",
    },
    {
      question: "Ist Anarlog Open Source?",
      answer:
        "Ja. Die Desktop-App ist in Rust mit GPUI entwickelt und steht unter der MIT-Lizenz. Den Quellcode finden Sie auf GitHub.",
    },
  ],
};
