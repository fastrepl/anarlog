import AsyncStorage from "@react-native-async-storage/async-storage";
import {
  AuthApiError,
  AuthSessionMissingError,
  type Session,
  type SupabaseClient,
} from "@supabase/supabase-js";
import { randomUUID } from "expo-crypto";
import * as Linking from "expo-linking";
import * as WebBrowser from "expo-web-browser";
import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

import {
  consumeAuthCallback,
  pendingAuthStorageKey,
} from "@/auth/auth-callback";
import {
  decodeJwtPayload,
  deriveBillingInfo,
  type BillingInfo,
} from "@/auth/billing";
import { refreshBillingEntitlement as retryBillingEntitlement } from "@/auth/billing-handoff";
import { authStorageKey, supabase } from "@/auth/client";
import { requiresPro } from "@/auth/companion";
import {
  AuthSessionMachine,
  type AuthSessionState,
} from "@/auth/session-machine";
import {
  buildSignInUrl,
  lastSignInMethodStorageKey,
  parseAuthCallbackSignInMethod,
  parseLastSignInMethod,
  type SignInMethod,
} from "@/auth/sign-in";
import { useBillingInfo } from "@/auth/use-billing-info";
import {
  captureAnalytics,
  identifyAnalytics,
  resetAnalytics,
} from "@/lib/analytics";
import { env, hasSupabaseEnv } from "@/lib/env";
import {
  addOperationalBreadcrumb,
  captureOperationalError,
  setErrorReportingUser,
} from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";
import {
  refreshMobileSyncSession,
  suspendMobileSync,
} from "@/sync/mobile-sync";
import { updateWatchAccount } from "@/watch-connectivity";

export type AuthState = {
  status: "loading" | "signed_out" | "signed_in";
  bypass: boolean;
  session: Session | null;
  billing: BillingInfo;
  billingReady: boolean;
  lastSignInMethod: SignInMethod | null;
  signIn: (method: SignInMethod) => Promise<void>;
  refreshBilling: () => Promise<boolean>;
  signOut: () => Promise<void>;
};

const AuthContext = createContext<AuthState | null>(null);

const isFatalSessionError = (error: unknown): boolean => {
  if (error instanceof AuthSessionMissingError) {
    return true;
  }
  if (error instanceof AuthApiError) {
    return ["refresh_token_not_found", "refresh_token_already_used"].includes(
      error.code ?? "",
    );
  }
  return false;
};

// Offline fallback: a retryable getSession error must not lock a Pro user out
// of their local data — fall back to the persisted session.
async function readPersistedSession(): Promise<Session | null> {
  try {
    const raw = await AsyncStorage.getItem(authStorageKey);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Session;
    return parsed?.access_token && parsed?.refresh_token ? parsed : null;
  } catch (error) {
    captureOperationalError(error, {
      operation: "auth_persisted_session_read",
      level: "warning",
    });
    return null;
  }
}

async function clearInvalidSession(
  client: SupabaseClient,
  reason: "fatal_error" | "rejected",
) {
  const { error } = await client.auth
    .signOut({ scope: "local" })
    .catch((error: unknown) => ({ error }));
  if (error) {
    captureOperationalError(error, {
      operation: "auth_invalid_session_clear",
      level: "warning",
      tags: { reason },
    });
  }
}

export function AuthProvider({ children }: { children: ReactNode }) {
  const bypass = !hasSupabaseEnv;
  const machineRef = useRef<AuthSessionMachine | null>(null);
  if (!machineRef.current) {
    machineRef.current = new AuthSessionMachine();
  }
  const [machineState, setMachineState] = useState<AuthSessionState>(() =>
    machineRef.current!.getState(),
  );
  const [lastSignInMethod, setLastSignInMethod] = useState<SignInMethod | null>(
    null,
  );
  const lastCommittedUserIdRef = useRef<string | null>(null);
  const identifiedUserIdRef = useRef<string | null>(null);
  const reportedUndecodableUserIdRef = useRef<string | null>(null);
  const billingRefreshRef = useRef<Promise<boolean> | null>(null);
  // Prevents double init in React StrictMode (refresh token races)
  const initStartedRef = useRef(false);

  const syncSideEffectsForState = useCallback((nextState: AuthSessionState) => {
    const next = nextState.session;
    const userId = next?.user.id ?? null;
    if (lastCommittedUserIdRef.current !== userId) {
      billingRefreshRef.current = null;
      lastCommittedUserIdRef.current = userId;
    }
    setMachineState(nextState);
    if (nextState.status === "signed_in") {
      refreshMobileSyncSession({
        accountUserId: nextState.session.user.id,
        accessToken: nextState.session.access_token,
      });
    }
    setErrorReportingUser(userId);
    updateWatchAccount(
      next
        ? {
            userId: next.user.id,
            email: next.user.email ?? null,
          }
        : null,
    );
    if (
      next &&
      !decodeJwtPayload(next.access_token) &&
      reportedUndecodableUserIdRef.current !== userId
    ) {
      reportedUndecodableUserIdRef.current = userId;
      captureOperationalError(new Error("Mobile auth token decode failed"), {
        operation: "auth_token_decode",
        level: "warning",
      });
    } else if (!next) {
      reportedUndecodableUserIdRef.current = null;
    }
    if (userId && userId !== identifiedUserIdRef.current) {
      identifiedUserIdRef.current = userId;
      identifyAnalytics(userId);
    } else if (!userId) {
      identifiedUserIdRef.current = null;
    }
  }, []);

  const runStartupRestore = useCallback(
    (client: SupabaseClient) => {
      const machine = machineRef.current!;
      const startupEpoch = machine.beginStartupRestore();
      const handleGetSessionFailure = async (
        error: unknown,
        reason: "fatal_error" | "rejected",
      ) => {
        if (!machine.canApplyStartupRestore(startupEpoch)) {
          machine.discardSuppressedStartupRestore(startupEpoch);
          return;
        }
        if (isFatalSessionError(error)) {
          await clearInvalidSession(client, reason);
          const result = machine.commitStartupRestore(startupEpoch, {
            kind: "fatal_error",
          });
          if (result.applied) syncSideEffectsForState(result.state);
          return;
        }
        addOperationalBreadcrumb("auth_session_restore", {
          outcome: "persisted_fallback",
          reason:
            reason === "fatal_error"
              ? "get_session_error"
              : "get_session_rejected",
        });
        const persisted = await readPersistedSession();
        const result = machine.commitStartupRestore(startupEpoch, {
          kind: "persisted_fallback",
          session: persisted,
        });
        if (result.applied) syncSideEffectsForState(result.state);
      };

      void client.auth.getSession().then(
        async ({ data, error }) => {
          if (error) {
            await handleGetSessionFailure(error, "fatal_error");
            return;
          }
          const result = machine.commitStartupRestore(startupEpoch, {
            kind: "resolved",
            session: data.session ?? null,
          });
          if (result.applied) syncSideEffectsForState(result.state);
        },
        async (error) => {
          await handleGetSessionFailure(error, "rejected");
        },
      );
    },
    [syncSideEffectsForState],
  );

  const acceptAuthTokens = useCallback(
    async (accessToken: string, refreshToken: string): Promise<boolean> => {
      const client = supabase;
      if (!client) {
        return false;
      }

      const machine = machineRef.current!;
      const capturedSignOutEpoch = machine.beginDeepLinkSignIn();
      try {
        const { data, error } = await client.auth.setSession({
          access_token: accessToken,
          refresh_token: refreshToken,
        });
        if (error) {
          captureOperationalError(error, {
            operation: "auth_session_set",
            tags: { method: "browser_handoff" },
          });
          captureAnalytics("auth_failed", {
            method: "browser_handoff",
            failure_stage: "set_session",
          });
          const failed = machine.finishDeepLinkSignIn(capturedSignOutEpoch, {
            ok: false,
          });
          if (failed.needsStartupRestore) runStartupRestore(client);
          return false;
        }
        const committed = machine.finishDeepLinkSignIn(capturedSignOutEpoch, {
          ok: true,
          session: data.session ?? null,
        });
        if (committed.applied) {
          syncSideEffectsForState(committed.state);
        }
        return true;
      } catch (error) {
        captureOperationalError(error, {
          operation: "auth_session_set",
          tags: { method: "browser_handoff" },
        });
        captureAnalytics("auth_failed", {
          method: "browser_handoff",
          failure_stage: "set_session",
        });
        const failed = machine.finishDeepLinkSignIn(capturedSignOutEpoch, {
          ok: false,
        });
        if (failed.needsStartupRestore) runStartupRestore(client);
        return false;
      }
    },
    [runStartupRestore, syncSideEffectsForState],
  );

  const handleCompletedAuthCallback = useCallback(
    async (url: string, expectedSignInMethod?: SignInMethod) => {
      const tokens = await consumeAuthCallback({
        url,
        scheme: env.appScheme,
        storage: AsyncStorage,
        installSession: ({ accessToken, refreshToken }) =>
          acceptAuthTokens(accessToken, refreshToken),
      });
      if (!tokens) return false;

      const signInMethod =
        parseAuthCallbackSignInMethod(url) ?? expectedSignInMethod;
      if (!signInMethod) return true;

      setLastSignInMethod(signInMethod);
      try {
        await AsyncStorage.setItem(lastSignInMethodStorageKey, signInMethod);
      } catch (error) {
        captureOperationalError(error, {
          operation: "auth_last_sign_in_method_write",
          level: "warning",
        });
      }
      return true;
    },
    [acceptAuthTokens],
  );

  useMountEffect(() => {
    let active = true;
    void AsyncStorage.getItem(lastSignInMethodStorageKey).then(
      (value) => {
        if (active) {
          setLastSignInMethod(parseLastSignInMethod(value));
        }
      },
      (error) => {
        captureOperationalError(error, {
          operation: "auth_last_sign_in_method_read",
          level: "warning",
        });
      },
    );
    return () => {
      active = false;
    };
  });

  useMountEffect(() => {
    const client = supabase;
    if (!client) {
      return;
    }

    if (!initStartedRef.current) {
      initStartedRef.current = true;
      runStartupRestore(client);
    }

    const {
      data: { subscription },
    } = client.auth.onAuthStateChange((event, nextSession) => {
      const result = machineRef.current!.applyAuthStateChange(
        event,
        nextSession,
      );
      if (!result.applied) return;
      syncSideEffectsForState(result.state);
      if (event === "SIGNED_IN" && nextSession) {
        captureAnalytics("user_signed_in", {
          method: "browser_handoff",
        });
      } else if (event === "SIGNED_OUT") {
        resetAnalytics();
      }
    });

    return () => {
      subscription.unsubscribe();
    };
  });

  useMountEffect(() => {
    if (!supabase) {
      return;
    }

    const subscription = Linking.addEventListener("url", (event) => {
      void handleCompletedAuthCallback(event.url);
    });
    void Linking.getInitialURL().then(
      (url) => {
        if (url) {
          void handleCompletedAuthCallback(url);
        }
      },
      (error) => {
        captureOperationalError(error, {
          operation: "auth_initial_url_read",
          level: "warning",
        });
      },
    );

    return () => {
      subscription.remove();
    };
  });

  const signIn = useCallback(
    async (signInMethod: SignInMethod) => {
      if (!supabase) {
        return;
      }

      captureAnalytics("auth_started", {
        method: "browser_handoff",
        sign_in_method: signInMethod,
        entry_point: "mobile_sign_in",
      });
      try {
        const state = randomUUID();
        await AsyncStorage.setItem(
          pendingAuthStorageKey,
          JSON.stringify({ state, createdAt: Date.now() }),
        );
        const result = await WebBrowser.openAuthSessionAsync(
          buildSignInUrl(
            env.appUrl,
            signInMethod,
            env.appScheme,
            state,
            requiresPro ? "ios" : undefined,
          ),
          `${env.appScheme}://auth/callback`,
        );
        if (result.type === "success") {
          await handleCompletedAuthCallback(result.url, signInMethod);
        } else {
          captureAnalytics("auth_failed", {
            method: "browser_handoff",
            sign_in_method: signInMethod,
            failure_stage: "cancelled",
          });
        }
      } catch (error) {
        captureOperationalError(error, {
          operation: "auth_browser_open",
          tags: { method: "browser_handoff" },
        });
        captureAnalytics("auth_failed", {
          method: "browser_handoff",
          sign_in_method: signInMethod,
          failure_stage: "open_browser",
        });
        throw error;
      }
    },
    [handleCompletedAuthCallback],
  );

  const refreshBilling = useCallback((): Promise<boolean> => {
    const client = supabase;
    if (!client) return Promise.resolve(true);
    if (billingRefreshRef.current) return billingRefreshRef.current;
    const machine = machineRef.current!;
    const guard = machine.captureRefreshGuard();
    if (!guard) return Promise.resolve(false);

    let lastError: unknown;
    const task = retryBillingEntitlement({
      refresh: async () => {
        const current = machine.getState();
        if (
          current.status !== "signed_in" ||
          current.session.user.id !== guard.accountId
        ) {
          return false;
        }
        const { data, error } = await client.auth.refreshSession();
        if (error) {
          lastError = error;
          return false;
        }

        const committed = machine.commitTokenRefresh(
          guard,
          data.session ?? null,
        );
        if (!committed.applied || committed.state.status !== "signed_in") {
          return false;
        }
        syncSideEffectsForState(committed.state);
        return deriveBillingInfo(
          decodeJwtPayload(committed.state.session.access_token),
        ).isPro;
      },
    })
      .then((unlocked) => {
        if (!unlocked && lastError) {
          captureOperationalError(lastError, {
            operation: "billing_entitlement_refresh",
            level: "warning",
          });
        }
        return unlocked;
      })
      .finally(() => {
        if (billingRefreshRef.current === task)
          billingRefreshRef.current = null;
      });
    billingRefreshRef.current = task;
    return task;
  }, [syncSideEffectsForState]);

  const signOut = useCallback(async () => {
    if (!supabase) {
      return;
    }

    const signedOut = machineRef.current!.beginSignOut();
    syncSideEffectsForState(signedOut.state);
    suspendMobileSync();
    captureAnalytics("user_signed_out");
    resetAnalytics();

    const { error } = await supabase.auth
      .signOut({ scope: "local" })
      .catch((error: unknown) => ({ error }));
    if (error) {
      captureOperationalError(error, {
        operation: "auth_sign_out",
        level: "warning",
      });
      // auth-js can early-return without clearing storage; force local cleanup
      // so the session cannot silently resurrect on next launch.
      supabase.auth.stopAutoRefresh();
      await AsyncStorage.removeItem(authStorageKey).catch((storageError) => {
        captureOperationalError(storageError, {
          operation: "auth_storage_clear",
          level: "warning",
        });
      });
    }
  }, [syncSideEffectsForState]);

  const session = bypass ? null : machineState.session;
  const accessToken = session?.access_token ?? null;
  const payload = useMemo(
    () => (accessToken ? decodeJwtPayload(accessToken) : null),
    [accessToken],
  );
  const billing = useBillingInfo(payload);

  const status: AuthState["status"] = bypass
    ? "signed_in"
    : machineState.status;
  // `payload` is derived from the session in the same render, so it is only ever
  // null here because the token failed to decode. Gating on it would wedge the
  // app on a loading spinner with no way out, so an undecodable token resolves
  // as ready without entitlement instead.
  const billingReady = bypass || status !== "loading";

  const value = useMemo<AuthState>(
    () => ({
      status,
      bypass,
      session,
      billing,
      billingReady,
      lastSignInMethod,
      signIn,
      refreshBilling,
      signOut,
    }),
    [
      status,
      bypass,
      session,
      billing,
      billingReady,
      lastSignInMethod,
      signIn,
      refreshBilling,
      signOut,
    ],
  );

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth(): AuthState {
  const value = useContext(AuthContext);
  if (!value) {
    throw new Error("useAuth must be used within AuthProvider");
  }
  return value;
}
