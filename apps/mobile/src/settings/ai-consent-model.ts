import {
  providersFor,
  type ProviderKind,
  type SUMMARY_PROVIDERS,
  type TRANSCRIPTION_PROVIDERS,
} from "./providers-model";

export const PRIVACY_POLICY_URL = "https://anarlog.so/privacy";

export const ANARLOG_STT_SUBPROCESSORS =
  "Soniox, Deepgram, AssemblyAI, Gladia, ElevenLabs, Fireworks AI, OpenAI, Mistral, and Alibaba Cloud";

export const ANARLOG_LLM_SUBPROCESSORS =
  "OpenRouter (routing with zero data retention to Anthropic, OpenAI, Google, xAI, Moonshot AI, DeepSeek, Z.AI, and Mistral)";

const SUBSCRIPTION_RECIPIENT_NAMES: Record<string, string> = {
  chatgpt: "OpenAI (ChatGPT subscription)",
  claude: "Anthropic (Claude subscription)",
  grok: "xAI (Grok subscription)",
  github_copilot: "GitHub Copilot",
  kimi_code: "Moonshot AI (Kimi Code subscription)",
};

export type AiConsentRecipient = {
  key: string;
  kind: ProviderKind;
  providerId: string;
  providerName: string;
  recipientSummary: string;
  dataSummary: string;
  purposeSummary: string;
  isAnarlogManaged: boolean;
};

export class AiConsentRequiredError extends Error {
  readonly recipient: AiConsentRecipient;

  constructor(recipient: AiConsentRecipient) {
    super(
      `Permission to share data with ${recipient.providerName} is required before continuing. You can allow it when prompted or in Settings → Privacy.`,
    );
    this.name = "AiConsentRequiredError";
    this.recipient = recipient;
  }
}

function extractNormalizedHost(baseUrl?: string): string | null {
  if (!baseUrl) return null;
  try {
    const parsed = new URL(baseUrl.trim());
    return parsed.host ? parsed.host.toLowerCase() : null;
  } catch {
    return null;
  }
}

export type AiConsentProviderRef = {
  provider: string;
  baseUrl?: string;
};

function resolveRecipientEndpoint(
  kind: ProviderKind,
  config: AiConsentProviderRef,
): {
  providerId: string;
  definition:
    | (typeof TRANSCRIPTION_PROVIDERS)[number]
    | (typeof SUMMARY_PROVIDERS)[number]
    | undefined;
  configuredHost: string | null;
  usesScopedHost: boolean;
} {
  const providerId = config.provider.trim();
  const definition = providersFor(kind).find(
    (entry) => entry.id === providerId,
  );
  if (providerId === "anarlog") {
    return {
      providerId,
      definition,
      configuredHost: null,
      usesScopedHost: false,
    };
  }
  const defaultHost = extractNormalizedHost(definition?.baseUrl);
  const configuredHost = extractNormalizedHost(config.baseUrl);
  const usesScopedHost =
    !definition ||
    !defaultHost ||
    (configuredHost !== null && configuredHost !== defaultHost);
  return { providerId, definition, configuredHost, usesScopedHost };
}

export function aiConsentRecipientKey(
  kind: ProviderKind,
  config: AiConsentProviderRef,
): string {
  const { providerId, configuredHost, usesScopedHost } =
    resolveRecipientEndpoint(kind, config);
  if (usesScopedHost && configuredHost) {
    return `${kind}:${providerId}:${configuredHost}`;
  }
  return `${kind}:${providerId}`;
}

export function describeAiRecipient(
  kind: ProviderKind,
  config: AiConsentProviderRef,
): AiConsentRecipient {
  const { providerId, definition, configuredHost, usesScopedHost } =
    resolveRecipientEndpoint(kind, config);
  const key = aiConsentRecipientKey(kind, config);
  const dataSummary =
    kind === "stt"
      ? "Audio recordings (plus language and dictionary settings)"
      : "Transcripts and meeting notes (including note titles)";
  const purposeSummary =
    kind === "stt" ? "Transcription" : "AI summaries and titles";

  if (providerId === "anarlog") {
    return {
      key,
      kind,
      providerId,
      providerName:
        kind === "stt"
          ? "Anarlog Cloud (Transcription)"
          : "Anarlog Cloud (Summaries)",
      recipientSummary:
        kind === "stt"
          ? `Anarlog (Fastrepl, Inc.) and its speech-to-text providers: ${ANARLOG_STT_SUBPROCESSORS}.`
          : `Anarlog (Fastrepl, Inc.) via ${ANARLOG_LLM_SUBPROCESSORS}.`,
      dataSummary,
      purposeSummary,
      isAnarlogManaged: true,
    };
  }

  if (providerId === "custom") {
    return {
      key,
      kind,
      providerId,
      providerName: configuredHost
        ? `Custom (${configuredHost})`
        : "Custom provider",
      recipientSummary: configuredHost
        ? `Your configured custom endpoint at ${configuredHost}.`
        : "Your configured custom AI endpoint.",
      dataSummary,
      purposeSummary,
      isAnarlogManaged: false,
    };
  }

  const baseName =
    SUBSCRIPTION_RECIPIENT_NAMES[providerId] ?? definition?.name ?? providerId;
  const scopedHost = usesScopedHost ? configuredHost : null;
  const providerName = scopedHost ? `${baseName} (${scopedHost})` : baseName;
  const purposeLabel = kind === "stt" ? "transcription" : "summary";
  const recipientSummary =
    providerId === "openrouter"
      ? scopedHost
        ? `OpenRouter at ${scopedHost} and its upstream AI model providers (your configured provider).`
        : "OpenRouter and its upstream AI model providers (your configured provider)."
      : scopedHost
        ? `${baseName} at ${scopedHost} (your configured ${purposeLabel} provider).`
        : `${baseName} (your configured ${purposeLabel} provider).`;

  return {
    key,
    kind,
    providerId,
    providerName,
    recipientSummary,
    dataSummary,
    purposeSummary,
    isAnarlogManaged: false,
  };
}

export function normalizeConsentedRecipients(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const unique = new Set<string>();
  for (const entry of value) {
    if (typeof entry !== "string") continue;
    const trimmed = entry.trim();
    if (trimmed) unique.add(trimmed);
  }
  return [...unique].sort();
}

export function hasAiRecipientConsent(
  consentedRecipients: readonly string[],
  recipientKey: string,
): boolean {
  return consentedRecipients.includes(recipientKey);
}

export function missingAiConsentRecipients(
  consentedRecipients: readonly string[],
  recipients: readonly AiConsentRecipient[],
): AiConsentRecipient[] {
  const seen = new Set<string>();
  const missing: AiConsentRecipient[] = [];
  for (const recipient of recipients) {
    if (seen.has(recipient.key)) continue;
    seen.add(recipient.key);
    if (!hasAiRecipientConsent(consentedRecipients, recipient.key)) {
      missing.push(recipient);
    }
  }
  return missing;
}

export function summarizeAiConsentStatus(
  consentedRecipients: readonly string[],
  activeRecipients: readonly AiConsentRecipient[],
): {
  hasAnyConsent: boolean;
  allActiveConsented: boolean;
  consentedActiveRecipients: AiConsentRecipient[];
  missingActiveRecipients: AiConsentRecipient[];
} {
  const missingActiveRecipients = missingAiConsentRecipients(
    consentedRecipients,
    activeRecipients,
  );
  const missingKeys = new Set(missingActiveRecipients.map((item) => item.key));
  const seen = new Set<string>();
  const consentedActiveRecipients: AiConsentRecipient[] = [];
  for (const recipient of activeRecipients) {
    if (seen.has(recipient.key)) continue;
    seen.add(recipient.key);
    if (!missingKeys.has(recipient.key)) {
      consentedActiveRecipients.push(recipient);
    }
  }
  return {
    hasAnyConsent: consentedRecipients.length > 0,
    allActiveConsented:
      activeRecipients.length > 0 && missingActiveRecipients.length === 0,
    consentedActiveRecipients,
    missingActiveRecipients,
  };
}
