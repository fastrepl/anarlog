import type { LandingCopy } from "./index";

export const fr: LandingCopy = {
  title: "Compte rendu de réunion par IA, sans bot | Anarlog",
  description:
    "Une alternative open source à Granola et Noota. Gardez vos notes en local et choisissez où transcrire vos réunions pour garder la maîtrise de vos données.",
  headline: "Vos comptes rendus de réunion par IA, sans bot",
  subtitle:
    "Anarlog enregistre vos notes dans une base SQLite sur votre ordinateur. Sur un Mac avec puce Apple Silicon, la transcription se fait en direct sur l’appareil. Sous Windows et Linux, un modèle Whisper transcrit vos réunions en local après l’enregistrement.",
  download: "Télécharger Anarlog",
  platforms: "macOS · Windows et Linux en version bêta",
  example: {
    title: "Point d’équipe",
    quote: "« Je vous envoie la maquette corrigée d’ici vendredi. »",
    nextStep: "À faire",
    task: "Léa envoie la nouvelle maquette à l’équipe d’ici vendredi.",
    saved: "Enregistré sur cet appareil",
  },
  capture: {
    title: "Prenez des notes sans inviter de robot",
    body: "Vous lancez l’enregistrement. Anarlog capte le son du micro et celui de l’ordinateur, sans ajouter de participant à votre réunion Teams, Zoom ou Google Meet. Notez les décisions sur le vif, puis consultez la transcription pour compléter vos notes. Avant de commencer, prévenez les participants et recueillez les autorisations nécessaires.",
  },
  privacy: {
    title: "Souveraineté des données et conformité",
    topics: [
      {
        title: "Tout garder en local",
        body: "Vos notes sont enregistrées dans une base SQLite sur votre ordinateur. La transcription en direct sur l’appareil nécessite un Mac avec puce Apple Silicon. Les modèles Whisper transcrivent aussi en local sous Windows et Linux, après l’enregistrement. Pour travailler entièrement en local, choisissez aussi un modèle local pour les résumés, n’utilisez pas la recherche web dans le chat et désactivez la synchronisation et le partage dans le cloud.",
      },
      {
        title: "France et Belgique",
        body: "Le RGPD impose notamment de définir la finalité, la base légale et la durée de conservation. En France, examinez avec le comité social et économique (CSE) les conditions de mise en place, en particulier si l’outil permet de contrôler l’activité des salariés.",
      },
      {
        title: "Suisse et Québec",
        body: "En Suisse, tenez compte de la loi fédérale sur la protection des données (LPD). Au Québec, vérifiez les obligations issues de la loi 25, notamment avant de confier des renseignements personnels à un prestataire hors du Québec.",
      },
      {
        title: "Vos propres clés API (BYOK)",
        body: "Pour renforcer votre souveraineté numérique en Europe, vous pouvez choisir Mistral ou Scaleway pour les résumés et Gladia ou Speechmatics EU pour la transcription. Pour les fichiers audio, le point d’accès européen de Speechmatics est eu1.asr.api.speechmatics.com. Vérifiez la région de traitement et les conditions de conservation de chaque prestataire.",
      },
    ],
    cloud:
      "Où vos données sont-elles traitées ? Fastrepl héberge ses services cloud aux États-Unis et ne propose pas d’offre cloud certifiée dans l’UE. Vous pouvez travailler en local, choisir des services hébergés dans l’UE avec vos propres clés ou héberger vous-même l’infrastructure de capture.",
  },
  comparison: {
    title: "Anarlog, Granola, Noota ou Meetily ?",
    columns: ["Outil et source", "Enregistrement", "Traitement"],
    rows: [
      {
        product: "Anarlog",
        capture: "Micro et son de l’ordinateur, sans bot",
        processing:
          "Notes en local dans SQLite. Transcription sur l’appareil, chez le prestataire choisi ou, en option, via le cloud de Fastrepl aux États-Unis",
      },
      {
        product: "Granola",
        capture: "Son de l’appareil, sans bot",
        processing:
          "Transcription par des prestataires, notes hébergées aux États-Unis",
      },
      {
        product: "Noota",
        capture: "Audio de l’ordinateur sans bot, ou avec bot",
        processing: "Hébergement dans l’UE, environnement français en option",
      },
      {
        product: "Meetily",
        capture: "Application de bureau sans bot",
        processing: "Transcription et résumé possibles en local",
      },
    ],
  },
  procurement: {
    title: "Déployer Anarlog dans votre organisation",
    languageNote: "Les pages suivantes sont pour le moment en anglais.",
    pricing: "Tarifs",
    eu: "Union européenne et RGPD",
    security: "Sécurité des données",
    enterprise: "Offre entreprise",
    contact: "Prendre rendez-vous",
  },
  faqTitle: "Questions fréquentes",
  faqs: [
    {
      question: "Comment obtenir un compte rendu sans bot dans Teams ?",
      answer:
        "Ouvrez Anarlog sur l’ordinateur qui diffuse la réunion, autorisez l’accès au micro et au son du système, puis lancez l’enregistrement après avoir informé les participants. Vous pouvez ensuite relire et corriger le résumé.",
    },
    {
      question:
        "La prise de notes en local suffit-elle pour respecter le RGPD ?",
      answer:
        "Non. Elle limite les transferts, mais ne remplace pas l’information des personnes, le choix d’une base légale ni la gestion des accès et des demandes de suppression.",
    },
    {
      question: "Peut-on transcrire une réunion sans connexion Internet ?",
      answer:
        "Oui, sur un Mac avec puce Apple Silicon, sous Windows ou sous Linux, une fois le modèle de transcription téléchargé. Pour produire aussi le compte rendu hors ligne, installez un modèle de langue local, par exemple avec Ollama.",
    },
    {
      question: "Quelles sont les possibilités sous Windows et Linux ?",
      answer:
        "Les deux versions sont en bêta. Les notes restent sur votre ordinateur et un modèle Whisper peut transcrire l’enregistrement en local une fois la réunion terminée. La transcription en direct nécessite un service distant ou un serveur compatible que vous hébergez.",
    },
    {
      question: "Que reçoit le prestataire si j’utilise ma propre clé API ?",
      answer:
        "Le service de transcription reçoit le son. Le modèle chargé de rédiger le compte rendu reçoit du texte, notamment vos notes ou la transcription. Vous pouvez les choisir séparément.",
    },
    {
      question: "Comment préparer une présentation au CSE ?",
      answer:
        "Partez d’une réunion fictive. Montrez qui peut démarrer l’enregistrement, où le fichier audio est conservé, comment le supprimer et qui peut consulter le compte rendu.",
    },
    {
      question: "Le code source d’Anarlog est-il accessible ?",
      answer:
        "Oui. L’application de bureau est développée en Rust avec GPUI. Son code est disponible sur GitHub sous licence MIT.",
    },
  ],
};
