import {
  describeAiRecipient,
  missingAiConsentRecipients,
  type AiConsentRecipient,
} from "./ai-consent-model";
import {
  getPrivacyPreferences,
  grantAiDataSharingConsent,
  loadPrivacyPreferences,
} from "./privacy-store";
import { readProviderConfig } from "./providers";
import {
  ON_DEVICE_TRANSCRIPTION_PROVIDER,
  type ProviderKind,
} from "./providers-model";

export type AiConsentEntryPoint =
  | "recording"
  | "transcription"
  | "summary"
  | "settings";

export type AiConsentDecision =
  | "allowed"
  | "local_only"
  | "without_summaries"
  | "declined";

export type AiConsentPromptRequest = {
  id: number;
  recipients: readonly AiConsentRecipient[];
  entryPoint: AiConsentEntryPoint;
};

type ActivePrompt = {
  request: AiConsentPromptRequest;
  resolve: (decision: AiConsentDecision) => void;
};

let nextPromptId = 0;
let activePrompt: ActivePrompt | null = null;
let resolvingPromptId: number | null = null;
const promptListeners = new Set<() => void>();

function publishPrompt(next: ActivePrompt | null) {
  activePrompt = next;
  promptListeners.forEach((listener) => listener());
}

export function getAiConsentPrompt(): AiConsentPromptRequest | null {
  return activePrompt?.request ?? null;
}

export function subscribeAiConsentPrompt(listener: () => void): () => void {
  promptListeners.add(listener);
  return () => {
    promptListeners.delete(listener);
  };
}

export async function resolveActiveAiRecipients(
  accountId: string | null,
  kinds: readonly ProviderKind[],
  options?: {
    hasPro?: boolean;
    bypass?: boolean;
    includeInaccessible?: boolean;
  },
): Promise<AiConsentRecipient[]> {
  const configs = await Promise.all(
    kinds.map(async (kind) => ({
      kind,
      config: await readProviderConfig(accountId, kind),
    })),
  );
  const canUseAnarlog =
    options?.includeInaccessible === true ||
    options?.bypass === true ||
    options?.hasPro !== false;
  const recipients: AiConsentRecipient[] = [];
  for (const { kind, config } of configs) {
    if (config.provider === "anarlog" && !canUseAnarlog) continue;
    if (config.provider === ON_DEVICE_TRANSCRIPTION_PROVIDER) continue;
    recipients.push(describeAiRecipient(kind, config));
  }
  return recipients;
}

export async function requestAiDataSharingConsent({
  accountId,
  kinds,
  entryPoint,
  hasPro,
  bypass,
  includeInaccessible,
}: {
  accountId: string | null;
  kinds: readonly ProviderKind[];
  entryPoint: AiConsentEntryPoint;
  hasPro?: boolean;
  bypass?: boolean;
  includeInaccessible?: boolean;
}): Promise<AiConsentDecision> {
  await loadPrivacyPreferences().catch(() => {});
  const recipients = await resolveActiveAiRecipients(accountId, kinds, {
    hasPro,
    bypass,
    includeInaccessible,
  });
  const missing = missingAiConsentRecipients(
    getPrivacyPreferences().aiConsentedRecipients,
    recipients,
  );
  if (missing.length === 0) return "allowed";
  if (activePrompt) return "declined";

  return new Promise<AiConsentDecision>((resolve) => {
    nextPromptId += 1;
    publishPrompt({
      request: {
        id: nextPromptId,
        recipients: missing,
        entryPoint,
      },
      resolve,
    });
  });
}

export async function resolveAiConsentPrompt(
  decision: AiConsentDecision,
): Promise<void> {
  const current = activePrompt;
  if (!current || resolvingPromptId === current.request.id) return;
  resolvingPromptId = current.request.id;
  try {
    if (decision === "allowed") {
      await grantAiDataSharingConsent(
        current.request.recipients.map((recipient) => recipient.key),
      );
    }
    if (activePrompt?.request.id !== current.request.id) return;
    publishPrompt(null);
    current.resolve(decision);
  } finally {
    if (resolvingPromptId === current.request.id) {
      resolvingPromptId = null;
    }
  }
}
