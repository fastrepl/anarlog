export const TRUST_CENTER_UPDATED_ON = "2026-12-09";

export const securityReviewAnswers = [
  {
    question: "How is meeting content encrypted?",
    summary:
      "Notes live in local SQLite on the device. Cloud Sync encrypts content on the device before upload; Fastrepl only stores ciphertext plus operational metadata.",
    detail:
      "The desktop app stores notes, transcripts, and meeting metadata in a local SQLite database. Optional Cloud Sync encrypts that content on the device with keys derived from a recovery key that stays in the operating-system keychain and never reaches Fastrepl. Sync servers see encrypted records plus account and workspace identifiers, timestamps, sizes, and device names — not titles or note content. Data in transit uses HTTPS/TLS. Shared notes and Cloud API & Connectors are separate, opt-in paths that store a server-readable copy so a recipient or agent can open the note.",
  },
  {
    question: "Where does data live, and which jurisdiction applies?",
    summary:
      "Notes and transcripts live in local SQLite. Fastrepl operates its cloud in the United States. For EU processing, check the location of each chosen provider, gateway, sync service and integration.",
    detail:
      "Local notes, transcripts, and recordings live on the employee's computer in local SQLite (for example, ~/Library/Application Support/anarlog/app.db on macOS or %APPDATA%\\anarlog\\app.db on Windows). Fastrepl-operated cloud — accounts, optional Cloud Sync ciphertext, shared notes, and hosted AI/transcription gateways — currently runs in the United States, and we do not offer a certified-cloud EU SKU today. For EU, EEA, Swiss, and UK organizations that cannot send meeting data to US servers, lock cloud_sync_enabled, telemetry_consent, and antigravity_enabled (Google Antigravity sends meeting content to Google) to false via managed_settings.json and use on-device transcription (25 European languages via Soniqo on Apple Silicon) plus local models (Ollama/LM Studio), EU-hosted BYOK endpoints (Mistral, Gladia, Speechmatics EU, Azure EU), an internal gateway (such as Bifrost or LiteLLM), or the customer-hosted enterprise capture data plane.",
  },
  {
    question: "How long do you keep data?",
    summary:
      "Local data stays until the user or IT retention policy removes it. Cloud data we control is deleted within 30 days of account deletion, and audio uploaded for cloud transcription is deleted when the job finishes.",
    detail:
      "Local notes, transcripts, and recordings stay on the device until the user removes them. Desktop audio retention is configurable — and lockable via managed_settings.json — to none (Don't save), 1 day, 3 days, 1 week, 1 month, or forever. Cloud Sync records, transcription results, shared notes, and Cloud API copies are deleted within 30 days of account deletion unless the law requires a longer hold. Audio uploaded for cloud transcription is deleted from our storage once the job completes. Cloud API copies are deleted when the feature is turned off. Shared notes remain available until sharing stops, workspace retention expires, or the account is deleted.",
  },
  {
    question: "Do you train models on our meetings?",
    summary:
      "Fastrepl does not train models on notes, transcripts, audio, or connected calendar data. Review the selected AI provider if you use hosted or bring-your-own-key models.",
    detail:
      "Fastrepl does not use notes, transcripts, audio, or connected calendar data to train AI models, and we do not sell that data. If a team uses on-device transcription and a local language model, meeting content never leaves the device for AI. If they use Anarlog Cloud or a bring-your-own-key provider, the audio or text needed for that request goes to the selected provider under that provider's terms — review that provider's retention and training policy before sending sensitive meetings. Google Antigravity, an optional desktop sign-in to a Google AI plan, sends transcripts, notes, and chat messages to Google under Google's Antigravity terms, which let Google use them to improve its products and machine learning, with human review; lock it off with antigravity_enabled set to false in managed_settings.json.",
  },
  {
    question: "Who are your subprocessors?",
    summary:
      "Hosting, encrypted sync storage, payments, analytics, and optional speech-to-text or AI providers. None of them join the meeting.",
    detail:
      "The current processor list lives in the table below and in the privacy policy. Providers receive only what the enabled feature needs. Cloud Sync storage holds ciphertext. Speech-to-text and model providers receive content only when a user selects a hosted or bring-your-own-key route. Analytics and error tools are designed not to include meeting audio, transcripts, notes, or summaries.",
  },
  {
    question: "Does a bot join our calls?",
    summary:
      "No. The desktop app captures microphone and system audio locally. Nothing is added to the participant list.",
    detail:
      "Anarlog does not send a meeting bot into Zoom, Google Meet, Microsoft Teams, or other calls. Capture happens on the desktop from microphone and system audio. That is the product, not a setting. Customer-hosted Meet or Zoom workers, when used by an enterprise pilot, are a separate capture path and are disclosed as such — they are not the default desktop product.",
  },
];

export const architectureLayers = [
  {
    title: "Employee devices",
    body: "Canonical notes, transcripts, recordings, and most settings live in local SQLite. The MIT-licensed desktop client is auditable.",
  },
  {
    title: "Optional Cloud Sync",
    body: "End-to-end encrypted replicas so other signed-in devices stay current. Fastrepl cannot read the recovery key or the note content.",
  },
  {
    title: "Optional AI and transcription",
    body: "On-device models, bring-your-own keys, or Anarlog Cloud. Content goes only to the provider the user selected for that request.",
  },
  {
    title: "Optional sharing and Cloud API",
    body: "A server-readable copy exists only when someone shares a note or turns on Cloud API & Connectors. Turning the API off deletes those copies.",
  },
];

export const subprocessors = [
  {
    name: "Vercel, Fly.io, Supabase, Render, Amazon Web Services, Cloudflare",
    purpose:
      "Hosting, authentication, encrypted sync storage, downloads, and bot checks on sign-in forms",
    receives:
      "Account data, operational metadata, end-to-end encrypted Cloud Sync records, and any server-side records created by an enabled cloud feature",
  },
  {
    name: "GitHub Pages",
    purpose:
      "Hosting the model list the desktop app checks at most once a day while model settings are open (fastrepl.github.io)",
    receives:
      "That request, including IP address; no account, device, or usage identifiers, and no notes, recordings, or API keys",
  },
  {
    name: "Mintlify",
    purpose: "Documentation site hosting (docs.anarlog.so)",
    receives:
      "Requests from documentation visitors, including IP address and browser details",
  },
  {
    name: "Nango",
    purpose: "Calendar and connected-account integrations",
    receives:
      "Encrypted OAuth tokens and the calendar or issue-tracker data needed for a connected feature",
  },
  {
    name: "Stripe",
    purpose: "Payments",
    receives: "Billing details; Fastrepl never stores card numbers",
  },
  {
    name: "PostHog, Google Analytics, Microsoft Clarity",
    purpose: "Product and website analytics",
    receives:
      "Pseudonymous usage events, page views, and optional website session replay — not meeting audio, transcripts, notes, or summaries",
  },
  {
    name: "Google Ads",
    purpose: "Ad conversion measurement on the marketing website",
    receives:
      "Ad clicks and desktop download conversions, only after a visitor accepts marketing cookies; never used for ad personalization",
  },
  {
    name: "Sentry, Honeycomb",
    purpose: "Error monitoring and observability",
    receives:
      "Sanitized diagnostics and crash reports with meeting content stripped",
  },
  {
    name: "Deepgram, Soniox, AssemblyAI, Gladia, ElevenLabs, Fireworks AI, OpenAI, Mistral, Alibaba Cloud",
    purpose: "Optional cloud transcription",
    receives:
      "Audio for a transcription job when a user selects a hosted speech-to-text route",
  },
  {
    name: "OpenRouter, routing to providers such as Anthropic, Google, and Mistral",
    purpose: "Optional cloud AI",
    receives:
      "The text and instructions needed for a summary or chat request the user starts",
  },
  {
    name: "Exa, Jina",
    purpose: "Optional web search from AI chat",
    receives: "Search queries when a user enables web search in chat",
  },
  {
    name: "Loops",
    purpose: "Email",
    receives:
      "Email address and the content of transactional or marketing messages",
  },
];

export const retentionRows = [
  {
    item: "Local notes, transcripts, and recordings",
    retention: "On the device until the user deletes them",
  },
  {
    item: "Desktop audio files",
    retention:
      "User-selected: don't save, 1 day, 3 days, 1 week, 1 month, or forever",
  },
  {
    item: "Cloud Sync, transcription results, shared notes, Cloud API copies",
    retention:
      "Deleted within 30 days of account deletion, unless the law requires a hold",
  },
  {
    item: "Audio uploaded for cloud transcription",
    retention: "Deleted from Fastrepl storage when the job completes",
  },
  {
    item: "Cloud API & Connectors copies",
    retention: "Deleted when the feature is turned off",
  },
];

export const certificationStatus = {
  claimed: [] as string[],
  planned:
    "ISO/IEC 27001:2022 and SOC 2 Type II programs (followed by AIUC-1 and HIPAA/BAA where applicable) are planned for Fastrepl-operated cloud and control-plane infrastructure once operational evidence is complete. This page does not claim any of them.",
  hostedTrustCenter:
    "A hosted trust center — the Vanta or Oneleet surface buyers expect — comes after those programs start. It will be a separate site, not this page.",
};

export const contractualDocs = [
  {
    label: "Privacy Policy",
    href: "/privacy/",
    note: "What we collect, local-first defaults, and processor list",
  },
  {
    label: "Terms of Service",
    href: "/terms/",
    note: "Contract for using Anarlog",
  },
  {
    label: "Data Processing Addendum",
    href: "mailto:team@fastrepl.com?subject=Anarlog%20DPA",
    note: "Standard DPA with EU SCCs available on request for enterprise evaluations",
  },
];

export const shipsToday = [
  "Desktop app on macOS, Windows, and Linux",
  "Bot-free local capture from microphone and system audio",
  "Local SQLite as the source of truth, plus Markdown and other exports",
  "On-device transcription (25 European languages via Soniqo on Apple Silicon) and local models, or bring-your-own API keys",
  "Optional end-to-end encrypted Cloud Sync",
  "Optional sharing and Cloud API & Connectors, each with a distinct data path",
  "SAML 2.0 SSO with server-enforced mandatory SSO, SCIM 2.0 provisioning, and fail-closed managed_settings.json endpoint lockdown",
];

export const shipsWithPartners = [
  "Customer-hosted capture data plane (Compose & Kubernetes Helm)",
  "Org-wide sharing, retention, and consent policies",
  "Self-hosted Cloud Sync & authentication backend (forthcoming)",
];

export const euDeploymentModes = [
  {
    mode: "Local-Only (Zero Cloud)",
    whereDataGoes:
      "Stays on employee devices in local SQLite. Soniqo Parakeet transcribes 25 European languages on-device (Apple Silicon); Ollama, LM Studio, Unsloth, or Apple Intelligence summarize locally.",
    fastreplSubprocessors:
      "Zero Fastrepl subprocessors receive meeting content while signed out with telemetry, crash reporting, and Cloud Sync locked off via managed_settings.json (note sharing and Cloud API & Connectors are outside managed policy and can create server-side copies while signed in).",
    bestFor:
      "Strict GDPR Art. 25 minimization, defense/government contractors, legal, and works-council reviews.",
  },
  {
    mode: "EU BYOK / Internal Gateway",
    whereDataGoes:
      "Notes are stored in local SQLite. Remote transcription sends audio to your chosen speech provider or gateway. Remote summaries send text to your language model provider. On Apple Silicon Macs, Windows and Linux, you can transcribe on-device and send only text for summaries.",
    fastreplSubprocessors:
      "Direct BYOK requests bypass Fastrepl’s hosted AI. Confirm EU processing with each provider, including any upstream service used by a gateway. Cloud Sync, sharing, Cloud API, Chat web search and external integrations can transfer data separately.",
    bestFor:
      "Consultancies and scaleups wanting frontier models or existing EU enterprise agreements without routing through Fastrepl.",
  },
  {
    mode: "Customer-Hosted Capture",
    whereDataGoes:
      "Commercially licensed control plane, Postgres, object storage, and Meet/Zoom RTMS capture workers run inside your own EU VPC (Docker Compose or Kubernetes Helm) with offline HMAC-SHA256 license validation.",
    fastreplSubprocessors:
      "Zero telemetry exported from your capture cluster; self-hosted E2EE sync & auth backend is forthcoming.",
    bestFor:
      "Organizations requiring server-side capture inside their own European cloud or private cluster.",
  },
  {
    mode: "Anarlog Cloud (Optional)",
    whereDataGoes:
      "Fastrepl-operated cloud services (auth, optional E2EE Cloud Sync ciphertext, shared notes, and managed AI gateways) currently run in the United States. We do not offer a certified EU cloud SKU today.",
    fastreplSubprocessors:
      "Listed in the subprocessor table on our Security page. Cloud Sync remains end-to-end encrypted; recovery keys never reach Fastrepl.",
    bestFor:
      "Teams comfortable with US-hosted Fastrepl infrastructure under SCCs and a signed DPA.",
  },
];

export const euGovernancePoints = [
  {
    title: "Data minimization by architecture (GDPR Art. 25)",
    body: 'Selecting a local model does not stop someone from switching to a remote one later. For local-only use on Apple Silicon Macs, lock current_stt_provider to soniqo or apple_speech in managed_settings.json. Then either lock intelligence_disabled to true, or lock current_llm_provider to apple_foundation, ollama, lmstudio or unsloth. For ollama, lmstudio and unsloth, also lock the matching ai_provider:llm base URL to a loopback address. Lock cloud_sync_enabled, telemetry_consent, crash_reporting_consent and antigravity_enabled to false and audio_retention to "none". On Windows and Linux, lock current_stt_provider to local_file (Whisper) instead and audio_retention to "oneDay" or longer, because Whisper transcribes after the recording ends. Stay signed out so that sharing, Cloud API and Chat web search are unavailable, disable external integrations and check device backups.',
  },
  {
    title: "Works council (Betriebsrat) friendly governance",
    body: "Admin usage counters are strictly metadata-only (active members, seats, enrolled devices, and 30-day share count). Admins cannot inspect private notes, transcripts, or employee recordings.",
  },
  {
    title: "Open-source auditability and zero lock-in",
    body: "The MIT-licensed desktop client is publicly auditable on GitHub, and every meeting lives in local SQLite with Markdown, CLI, and MCP export.",
  },
  {
    title: "Explicit European recording-consent posture",
    body: "Bot-free local capture still records participant voices and requires notice/consent under laws such as Germany's § 201 StGB. Anarlog keeps disclosure separate from legal consent and offers recording indicators, macOS Anarlog Camera badge support, and Slack Huddle chat disclosure (Zoom/Meet/Teams chat disclosure forthcoming).",
  },
];

export const euProcurementLinks = [
  {
    label: "EU DPIA & Works Council Packet",
    href: "https://docs.anarlog.so/enterprise/eu-gdpr-packet",
    note: "Art. 35 DPIA reference, Betriebsrat summary, and zero-cloud MDM recipes",
  },
  {
    label: "Security Questionnaire (SIG Lite / CAIQ)",
    href: "https://docs.anarlog.so/enterprise/security-questionnaire",
    note: "Pre-answered diligence responses covering residency, E2EE sync, and SSO/SCIM",
  },
  {
    label: "Managed Deployment & MDM",
    href: "https://docs.anarlog.so/enterprise/managed-deployment",
    note: "Fail-closed managed_settings.json lock reference",
  },
  {
    label: "Self-Hosting Architecture",
    href: "https://docs.anarlog.so/enterprise/self-hosting",
    note: "Customer-hosted capture data plane and local/VPC AI boundaries",
  },
];

export const pilotSteps = [
  {
    title: "Security review",
    body: "Forward this site to IT, security, and legal. The security page, privacy policy, and source-visible client are the packet. We answer questionnaires from the same facts — we will not invent certifications.",
  },
  {
    title: "Scoped pilot",
    body: "A founder-led trial with a named team, a defined data boundary (local-only, encrypted sync, or customer-hosted capture), and a success check you choose. No SDR queue.",
  },
  {
    title: "Rollout",
    body: "Expand seats and policies after the pilot. Workspace admin, SSO/SCIM, or a customer-hosted data plane land with the teams that need them — not as a surprise bot in every meeting.",
  },
];

export const proofStatus = {
  headline: "Named customer proof is not published yet",
  body: "We work directly with early enterprise partners. We will only publish a named or properly anonymized outcome after that partner approves the company context, constraint, deployment mode, and result. This page does not invent metrics or logos.",
};
