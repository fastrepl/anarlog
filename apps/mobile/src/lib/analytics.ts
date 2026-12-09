import AsyncStorage from "@react-native-async-storage/async-storage";
import Constants from "expo-constants";
import { randomUUID } from "expo-crypto";
import { AppState } from "react-native";

import { env } from "@/lib/env";
import {
  getPrivacyPreferences,
  loadPrivacyPreferences,
  subscribePrivacyPreferences,
} from "@/settings/privacy-store";

type AnalyticsValue = null | boolean | number | string | string[] | number[];

const FIRST_OPEN_KEY = "anarlog:analytics:first-opened";
const DISTINCT_ID_KEY = "anarlog:analytics:distinct-id";
const IDENTITY_KEY = "anarlog:analytics:identity";
const SESSION_TIMEOUT_MS = 30 * 60 * 1_000;
const appVersion = Constants.expoConfig?.version ?? "unknown";
const enabled = Boolean(env.posthogApiKey) && !__DEV__;
const SENSITIVE_PROPERTY_KEYS = new Set([
  "account_id",
  "body",
  "content",
  "email",
  "error",
  "file_path",
  "full_name",
  "message",
  "name",
  "note_title",
  "path",
  "prompt",
  "query",
  "request",
  "response",
  "team_id",
  "text",
  "transcript",
  "url",
  "user_id",
]);
const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
const UUID_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const SAFE_EVENT_NAME_PATTERN = /^[a-z0-9_$.-]+$/i;

type AnalyticsSession = { id: string; lastEventAt: number };
type AnalyticsIdentity = {
  accountUserId: string | null;
  anonymousId: string;
  // The account the anonymous id may have been linked to: null when it was
  // never linked, undefined when the stored record could not be read.
  linkedUserId: string | null | undefined;
  session: AnalyticsSession;
};
type EventIdentity = {
  distinctId: string;
  sessionId: string;
  anonDistinctId?: string;
};

let identity: Promise<AnalyticsIdentity> | null = null;
let accountUserId: string | null | undefined;
let accountChanges = 0;
let lifecycleStarted = false;

// Only UUIDs become distinct ids, so a corrupted value such as an email
// never reaches PostHog or Sentry.
function validId(value: unknown) {
  return typeof value === "string" && UUID_PATTERN.test(value) ? value : null;
}

function newSession(): AnalyticsSession {
  return { id: randomUUID(), lastEventAt: Date.now() };
}

async function loadIdentity(): Promise<AnalyticsIdentity> {
  const unreadable = {
    accountUserId: null,
    anonymousId: randomUUID(),
    linkedUserId: undefined,
    session: newSession(),
  };
  let stored: string | null;
  let legacyAnonymousId: string | null;
  try {
    [stored, legacyAnonymousId] = await Promise.all([
      AsyncStorage.getItem(IDENTITY_KEY),
      AsyncStorage.getItem(DISTINCT_ID_KEY),
    ]);
  } catch {
    return unreadable;
  }
  if (stored) {
    try {
      const record = JSON.parse(stored);
      const anonymousId = validId(record?.anonymousId);
      if (anonymousId) {
        return {
          ...unreadable,
          anonymousId,
          linkedUserId:
            typeof record.linkedUserId === "string"
              ? record.linkedUserId
              : null,
          accountUserId: validId(record.accountUserId),
        };
      }
    } catch {}
    return unreadable;
  }
  const legacyId = validId(legacyAnonymousId);
  if (legacyId) {
    return {
      ...unreadable,
      anonymousId: legacyId,
      linkedUserId: null,
    };
  }
  return startAnonymousIdentity(null);
}

async function saveIdentity({
  accountUserId,
  anonymousId,
  linkedUserId,
}: AnalyticsIdentity) {
  if (linkedUserId === undefined) return false;
  try {
    await AsyncStorage.setItem(
      IDENTITY_KEY,
      JSON.stringify({ anonymousId, linkedUserId, accountUserId }),
    );
    return true;
  } catch {
    return false;
  }
}

async function startAnonymousIdentity(
  accountUserId: string | null,
): Promise<AnalyticsIdentity> {
  const next = {
    accountUserId,
    anonymousId: randomUUID(),
    linkedUserId: null,
    session: newSession(),
  };
  await saveIdentity(next);
  return next;
}

function updateIdentity(
  update: (
    current: AnalyticsIdentity,
  ) => AnalyticsIdentity | Promise<AnalyticsIdentity>,
) {
  identity = (identity ?? loadIdentity()).then(update);
  return identity;
}

function eventIdentity(current: AnalyticsIdentity): EventIdentity {
  const now = Date.now();
  if (now - current.session.lastEventAt >= SESSION_TIMEOUT_MS) {
    current.session.id = randomUUID();
  }
  current.session.lastEventAt = now;
  return {
    distinctId: current.accountUserId ?? current.anonymousId,
    sessionId: current.session.id,
  };
}

function currentIdentity() {
  return updateIdentity((current) =>
    current.accountUserId === null && current.linkedUserId !== null
      ? startAnonymousIdentity(null)
      : current,
  );
}

async function captureIdentity() {
  return eventIdentity(await currentIdentity());
}

// Changes whenever the account changes. Undefined while no identity may be
// attached: analytics off, PostHog not configured, or auth restore not yet
// reported, since the saved account may be stale.
export function analyticsIdentityGeneration() {
  return enabled &&
    accountUserId !== undefined &&
    getPrivacyPreferences().analytics
    ? accountChanges
    : undefined;
}

// The distinct id events would use now, without sending an event or touching
// the session, while the identity is still the one `generation` was taken
// under.
export async function analyticsDistinctId(generation: unknown) {
  if (
    generation === undefined ||
    generation !== analyticsIdentityGeneration()
  ) {
    return undefined;
  }
  const current = await currentIdentity();
  return generation === analyticsIdentityGeneration()
    ? (current.accountUserId ?? current.anonymousId)
    : undefined;
}

function sanitizeAnalyticsProperties(properties: Record<string, unknown>) {
  return Object.fromEntries(
    Object.entries(properties).filter(([key, value]) => {
      const normalizedKey = key.toLowerCase();
      return (
        !SENSITIVE_PROPERTY_KEYS.has(normalizedKey) &&
        !normalizedKey.endsWith("_email") &&
        !normalizedKey.endsWith("_id") &&
        !normalizedKey.endsWith("_path") &&
        !normalizedKey.endsWith("_url") &&
        isSafeAnalyticsValue(key, value)
      );
    }),
  );
}

function isSafeAnalyticsValue(key: string, value: unknown): boolean {
  if (value === null || typeof value === "boolean") return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (typeof value === "string") {
    const allowsPath = key === "$screen_name";
    return (
      value.length > 0 &&
      value.length <= 96 &&
      !EMAIL_PATTERN.test(value) &&
      !UUID_PATTERN.test(value) &&
      (allowsPath
        ? /^[a-z0-9_.:{}<>/-]+$/i.test(value)
        : /^[a-z0-9_.:{}<>-]+$/i.test(value)) &&
      !(value.length >= 32 && /^[a-z0-9_-]+$/i.test(value))
    );
  }
  if (Array.isArray(value)) {
    return value.every((item) => isSafeAnalyticsValue(key, item));
  }
  return false;
}

function sanitizeAnalyticsEventName(event: string) {
  return event.length > 0 &&
    event.length <= 64 &&
    SAFE_EVENT_NAME_PATTERN.test(event)
    ? event
    : "analytics_event";
}

async function sendAnalytics(
  event: string,
  properties: Record<string, unknown> = {},
  resolveIdentity: () => Promise<EventIdentity> = captureIdentity,
) {
  if (!enabled || !getPrivacyPreferences().analytics) return;

  const pendingIdentity = resolveIdentity();

  const controller = new AbortController();
  const unsubscribe = subscribePrivacyPreferences(() => {
    if (!getPrivacyPreferences().analytics) controller.abort();
  });
  const timeout = setTimeout(() => controller.abort(), 1_000);
  try {
    const { distinctId, sessionId, anonDistinctId } = await pendingIdentity;
    await fetch(`${env.posthogHost.replace(/\/+$/, "")}/capture/`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      signal: controller.signal,
      body: JSON.stringify({
        api_key: env.posthogApiKey,
        event: sanitizeAnalyticsEventName(event),
        properties: {
          ...sanitizeAnalyticsProperties(properties),
          distinct_id: distinctId,
          ...(anonDistinctId ? { $anon_distinct_id: anonDistinctId } : {}),
          $session_id: sessionId,
          surface: "mobile",
          build_variant: env.appVariant,
          analytics_schema_version: 1,
          app_version: appVersion,
        },
      }),
    });
  } catch {
  } finally {
    unsubscribe();
    clearTimeout(timeout);
  }
}

export function captureAnalytics(
  event: string,
  properties: Record<string, AnalyticsValue> = {},
) {
  void sendAnalytics(event, properties);
}

export function screenAnalytics(pathname: string) {
  captureAnalytics("$screen", {
    $screen_name: pathname
      .split("/")
      .map((segment) => {
        let decoded = segment;
        try {
          decoded = decodeURIComponent(segment);
        } catch {
          return ":id";
        }
        return UUID_PATTERN.test(decoded) ||
          EMAIL_PATTERN.test(decoded) ||
          /^\d{6,}$/.test(decoded) ||
          decoded.length > 32
          ? ":id"
          : segment;
      })
      .join("/"),
  });
}

export function identifyAnalytics(id: string | null) {
  const userId = validId(id);
  if (userId === accountUserId) return;
  accountUserId = userId;
  accountChanges++;
  if (!userId) {
    void updateIdentity((current) =>
      current.accountUserId === null ? current : startAnonymousIdentity(null),
    );
    return;
  }

  let accountChanged = true;
  let anonDistinctId: string | undefined;
  const identified = updateIdentity(async (current) => {
    if (current.accountUserId === userId) {
      accountChanged = false;
      return current;
    }
    if (current.accountUserId !== null || current.linkedUserId !== null) {
      return startAnonymousIdentity(userId);
    }
    const linked = { ...current, accountUserId: userId, linkedUserId: userId };
    if (!(await saveIdentity(linked))) {
      return { ...current, accountUserId: userId };
    }
    anonDistinctId = current.anonymousId;
    return linked;
  });
  void identified.then((current) => {
    if (!accountChanged) return;
    void sendAnalytics("$identify", {}, async () => ({
      ...eventIdentity(current),
      anonDistinctId,
    }));
  });
}

export function resetAnalytics() {
  accountUserId = null;
  accountChanges++;
  void updateIdentity(() => startAnonymousIdentity(null));
}

let initialization: Promise<void> | null = null;

export function initializeAnalytics() {
  initialization ??= (async () => {
    await loadPrivacyPreferences().catch(() => {});
    if (!enabled) return;

    await sendAnalytics("app_started");
    await sendAnalytics("$app_opened");

    const firstOpen = await AsyncStorage.getItem(FIRST_OPEN_KEY).catch(
      () => null,
    );
    if (firstOpen === null) {
      await AsyncStorage.setItem(FIRST_OPEN_KEY, "1").catch(() => {});
      await sendAnalytics("app_first_opened", {
        first_open_marker: "local_install",
      });
    }

    if (lifecycleStarted) return;
    lifecycleStarted = true;
    let previousState = AppState.currentState;
    AppState.addEventListener("change", (nextState) => {
      if (nextState === previousState) return;
      if (nextState === "active") {
        captureAnalytics("$app_opened");
      } else if (previousState === "active") {
        captureAnalytics("$app_backgrounded");
      }
      previousState = nextState;
    });
  })();
  return initialization;
}
