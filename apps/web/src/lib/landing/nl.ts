import type { LandingCopy } from "./index";

export const nl: LandingCopy = {
  title: "Notuleren met AI, zonder bot | Anarlog",
  description:
    "Anarlog is een opensource-alternatief voor Granola. Bewaar je notities lokaal en kies zelf waar je gesprekken worden uitgeschreven, zonder vergaderbot.",
  headline: "Notuleren met AI, zonder bot",
  subtitle:
    "Anarlog bewaart je notities lokaal in SQLite. Op een Mac met Apple Silicon laat je gesprekken live uitschrijven op het apparaat zelf. Op Windows en Linux doet een Whisper-model dat na de opname, ook lokaal.",
  download: "Anarlog downloaden",
  platforms: "macOS · Windows en Linux in bèta",
  example: {
    title: "Teamoverleg",
    quote: "‘Ik stuur jullie uiterlijk vrijdag de aangepaste planning.’",
    nextStep: "Actiepunt",
    task: "Noor deelt de nieuwe planning uiterlijk vrijdag met het team.",
    saved: "Op dit apparaat opgeslagen",
  },
  capture: {
    title: "Geen extra deelnemer in je vergadering",
    body: "Anarlog neemt het geluid van je microfoon en je computer op. Je hoeft dus geen bot toe te laten in Teams, Zoom of Google Meet. Noteer tijdens het overleg wat je belangrijk vindt en zoek achteraf in het transcript op wie wat heeft toegezegd. Vertel vooraf dat je wilt opnemen en vraag toestemming waar dat nodig is.",
  },
  privacy: {
    title: "De AVG en de rol van de ondernemingsraad",
    topics: [
      {
        title: "Lokaal op je computer",
        body: "Anarlog bewaart je notities in een lokale SQLite-database. Voor live transcriptie op het apparaat heb je een Mac met Apple Silicon nodig. Whisper-modellen schrijven de opname achteraf ook lokaal uit op Windows en Linux. Wil je alles lokaal houden? Gebruik ook voor de samenvatting een lokaal model, zoek in de chat niet op het web en schakel synchronisatie en delen via de cloud uit.",
      },
      {
        title: "Nederland en Vlaanderen",
        body: "De AVG (GDPR) geldt in Nederland en België. Leg vast waarom je opneemt, op welke grondslag je dat doet, wie het verslag mag lezen en wanneer je de opname wist. Bespreek in Vlaanderen ook welke afspraken over opnames op de werkvloer gelden.",
      },
      {
        title: "Instemmingsrecht (WOR)",
        body: "Betrek in Nederland de ondernemingsraad bij de invoering. Ga na of de regeling instemming vereist op grond van artikel 27 van de Wet op de ondernemingsraden (WOR), bijvoorbeeld omdat je persoonsgegevens van medewerkers verwerkt of hun prestaties kunt volgen.",
      },
      {
        title: "Eigen API-sleutels (BYOK)",
        body: "Wil je gegevens binnen de EU laten verwerken? Denk aan Mistral of Scaleway voor samenvattingen en Gladia of Speechmatics EU voor transcriptie. Voor audiobestanden is het EU-eindpunt van Speechmatics eu1.asr.api.speechmatics.com. Controleer per dienst de regio, de verwerkersovereenkomst en de bewaartermijnen.",
      },
    ],
    cloud:
      "Fastrepl beheert zijn clouddiensten in de VS en biedt geen gecertificeerde EU-cloud aan. Moeten vergadergegevens in de EU blijven? Werk dan volledig lokaal, kies zelf een dienst met verwerking in de EU of host de opnamevoorziening op je eigen infrastructuur.",
  },
  comparison: {
    title: "Hoe leggen deze tools je overleg vast?",
    columns: ["Tool en bron", "Opname", "Verwerking"],
    rows: [
      {
        product: "Anarlog",
        capture: "Microfoon en systeemgeluid, zonder bot",
        processing:
          "Notities lokaal in SQLite. Transcriptie op het apparaat, via een provider naar keuze of optioneel via de Amerikaanse cloud van Fastrepl",
      },
      {
        product: "Granola",
        capture: "Geluid van je apparaat, zonder bot",
        processing: "Externe transcriptie, notities in de Amerikaanse cloud",
      },
      {
        product: "Meetily",
        capture: "Desktopapp zonder bot",
        processing: "Lokale transcriptie en samenvatting mogelijk",
      },
      {
        product: "Otter",
        label: "Bot-tools zoals Otter Notetaker",
        capture: "Een bot neemt deel aan de vergadering",
        processing: "Live transcriptie en samenvatting in Otter",
      },
    ],
  },
  procurement: {
    title: "Anarlog in je organisatie gebruiken",
    languageNote:
      "De volgende pagina’s zijn voorlopig alleen in het Engels beschikbaar.",
    pricing: "Prijzen",
    eu: "EU en AVG",
    security: "Gegevensbeveiliging",
    enterprise: "Zakelijk aanbod",
    contact: "Een gesprek inplannen",
  },
  faqTitle: "Veelgestelde vragen",
  faqs: [
    {
      question: "Kan ik met AI notuleren zonder bot in Teams?",
      answer:
        "Ja. Open Anarlog op dezelfde computer als Teams en geef de app toegang tot je microfoon en systeemgeluid. Je start de opname zelf, zonder een uitnodiging naar een bot te sturen.",
    },
    {
      question: "Is lokaal notuleren automatisch AVG-proof?",
      answer:
        "Nee. Lokaal werken beperkt de gegevens die je met anderen deelt. Je blijft verantwoordelijk voor onder meer een geldige grondslag, duidelijke informatie aan deelnemers en het tijdig wissen van opnames.",
    },
    {
      question: "Kan ik zonder internet een gesprek laten uitschrijven?",
      answer:
        "Ja, op een Mac met Apple Silicon en op Windows en Linux. Download vooraf een geschikt transcriptiemodel. Als je ook offline een samenvatting wilt maken, heb je daarnaast een lokaal taalmodel nodig.",
    },
    {
      question: "Werkt Anarlog op Windows en Linux?",
      answer:
        "Ja, beide versies zijn in bèta. Je notities staan lokaal en Whisper-modellen schrijven de opname achteraf uit op het apparaat. Voor live transcriptie gebruik je op deze systemen een externe dienst of een eigen compatibele server.",
    },
    {
      question:
        "Blijft alles op mijn computer als ik een eigen API-sleutel gebruik?",
      answer:
        "Nee. De gekozen transcriptiedienst ontvangt audio. Voor een samenvatting stuur je tekst, zoals je notities en het transcript, naar het gekozen taalmodel. Je kiest beide diensten los van elkaar.",
    },
    {
      question: "Wat kan ik de ondernemingsraad laten zien?",
      answer:
        "Gebruik een proefvergadering om te laten zien wanneer de opname begint en stopt. Laat ook zien waar de gegevens staan, wie erbij kan en hoe je de opname en de notulen verwijdert.",
    },
    {
      question: "Kan ik de broncode van Anarlog bekijken?",
      answer:
        "Ja. De desktopapp is gebouwd in Rust met GPUI. De broncode staat op GitHub en is beschikbaar onder de MIT-licentie.",
    },
  ],
};
