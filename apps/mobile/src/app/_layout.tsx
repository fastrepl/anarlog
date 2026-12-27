import * as Sentry from "@sentry/react-native";
import { QueryClientProvider } from "@tanstack/react-query";
import { type ErrorBoundaryProps, Stack, usePathname } from "expo-router";
import * as SplashScreen from "expo-splash-screen";
import { StatusBar } from "expo-status-bar";
import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { Text, View } from "react-native";
import { GestureHandlerRootView } from "react-native-gesture-handler";

import {
  getMobileCaptureActive,
  subscribeMobileCapture,
} from "@/audio/capture-lifecycle";
import { recoverInterruptedRecordings } from "@/audio/recover-recordings";
import { AuthProvider, useAuth } from "@/auth/context";
import { useTrial } from "@/auth/use-trial";
import { AiConsentHost } from "@/components/ai-consent-sheet";
import { BrandLoadingView } from "@/components/brand-loading-view";
import { ToastHost } from "@/components/toast-host";
import { Button } from "@/components/ui/button";
import { Spacing, Typography } from "@/constants/theme";
import { isOnDeviceTranscriptionAvailable } from "@/data/on-device-transcription";
import { OnDeviceTranscriptionLifecycle } from "@/data/on-device-transcription-lifecycle";
import { initializeAnalytics, screenAnalytics } from "@/lib/analytics";
import {
  addNavigationBreadcrumb,
  captureOperationalError,
  initializeErrorReporting,
} from "@/lib/error-reporting";
import { queryClient } from "@/lib/query-client";
import { useMountEffect } from "@/lib/use-mount-effect";
import { OnboardingScreen } from "@/onboarding/screen";
import { useOnboarding } from "@/onboarding/use-onboarding";
import { QuickActionLifecycle } from "@/quick-actions/quick-action-lifecycle";
import { AppLock } from "@/settings/app-lock";
import { createStyleHook, useColors } from "@/settings/theme-provider";
import {
  SystemTheme,
  ThemeProvider,
  useAppColorScheme,
} from "@/settings/theme-provider";
import { MobileSyncLifecycle } from "@/sync/mobile-sync-lifecycle";
import { useCloudSyncOptIn } from "@/sync/opt-in";
import { initializeWatchConnectivity } from "@/watch-connectivity";

void initializeErrorReporting().catch(() => {});
initializeWatchConnectivity();
SplashScreen.setOptions({ duration: 300, fade: true });

const routeErrorKeys = new WeakMap<Error, number>();
let nextRouteErrorKey = 0;

function getRouteErrorKey(error: Error) {
  const existing = routeErrorKeys.get(error);
  if (existing !== undefined) {
    return existing;
  }

  nextRouteErrorKey += 1;
  routeErrorKeys.set(error, nextRouteErrorKey);
  return nextRouteErrorKey;
}

function AnalyticsLifecycle() {
  const pathname = usePathname();
  const previousPathRef = useRef<string | null>(null);

  useMountEffect(() => {
    void initializeAnalytics();
  });

  useEffect(() => {
    const normalizedPathname = pathname.replace(/^\/note\/[^/]+/, "/note/:id");
    screenAnalytics(normalizedPathname);
    addNavigationBreadcrumb(previousPathRef.current, normalizedPathname);
    previousPathRef.current = normalizedPathname;
  }, [pathname]);

  return null;
}

function Screens({ accountUserId }: { accountUserId: string | null }) {
  const Colors = useColors();
  useMountEffect(() => {
    void recoverInterruptedRecordings(accountUserId).catch((error) => {
      captureOperationalError(error, {
        operation: "recording_recovery",
        level: "warning",
        tags: { stage: "candidate_query" },
      });
    });
  });

  return (
    <>
      <QuickActionLifecycle accountUserId={accountUserId} />
      <Stack
        screenOptions={{
          headerShown: false,
          contentStyle: { backgroundColor: Colors.paper },
        }}
      />
    </>
  );
}

function Gate() {
  const auth = useAuth();
  const trial = useTrial();
  const onboarding = useOnboarding();
  const captureActive = useSyncExternalStore(
    subscribeMobileCapture,
    getMobileCaptureActive,
    getMobileCaptureActive,
  );
  const cloudSyncEnabled = useCloudSyncOptIn(auth.session?.user.id ?? null);

  if (auth.bypass) return <Screens accountUserId={null} />;

  if (
    !captureActive &&
    (auth.status === "loading" ||
      (auth.status === "signed_in"
        ? !auth.billingReady || onboarding.loading
        : auth.lastSignInMethod === undefined))
  ) {
    return <BrandLoadingView />;
  }

  const session = auth.session;

  return (
    <>
      {session && auth.billing.isPro && (
        <MobileSyncLifecycle
          key={`${session.user.id}:${cloudSyncEnabled}`}
          accessToken={session.access_token}
          accountUserId={session.user.id}
          syncEnabled={cloudSyncEnabled}
        />
      )}
      {session && isOnDeviceTranscriptionAvailable() && (
        <OnDeviceTranscriptionLifecycle key={session.user.id} />
      )}
      {!captureActive && (!session || onboarding.pending) ? (
        <OnboardingScreen
          signedIn={session !== null}
          signIn={(method) => {
            if (auth.lastSignInMethod === null) onboarding.begin();
            return auth.signIn(method);
          }}
          lastSignInMethod={auth.lastSignInMethod}
          trialStarted={trial.data === true}
          microphoneSkipped={onboarding.microphoneSkipped}
          onSkipMicrophone={onboarding.skipMicrophone}
          onFinish={onboarding.complete}
        />
      ) : (
        <Screens accountUserId={session?.user.id ?? null} />
      )}
    </>
  );
}

function RouteError({
  error,
  retry,
}: {
  error: Error;
  retry: () => Promise<void>;
}) {
  const styles = useStyles();
  useMountEffect(() => {
    captureOperationalError(error, {
      operation: "route_render",
    });
  });

  const handleRetry = async () => {
    try {
      await retry();
    } catch (retryError) {
      captureOperationalError(retryError, {
        operation: "route_retry",
      });
    }
  };

  return (
    <View style={styles.routeError}>
      <Text style={styles.routeErrorTitle}>Something went wrong</Text>
      <Text style={styles.routeErrorBody}>
        Your notes are still stored on this device.
      </Text>
      <Button
        label="Try again"
        onPress={() => void handleRetry()}
        style={styles.routeErrorButton}
      />
    </View>
  );
}

export function ErrorBoundary({ error, retry }: ErrorBoundaryProps) {
  return (
    <RouteError key={getRouteErrorKey(error)} error={error} retry={retry} />
  );
}

function RootLayout() {
  const styles = useStyles();
  const [startupAnimationComplete, setStartupAnimationComplete] =
    useState(false);

  if (!startupAnimationComplete) {
    return (
      <SystemTheme>
        <BrandLoadingView
          animated={!startupAnimationComplete}
          onAnimationComplete={() => setStartupAnimationComplete(true)}
        />
      </SystemTheme>
    );
  }

  return (
    <GestureHandlerRootView style={styles.root}>
      <QueryClientProvider client={queryClient}>
        <ThemeProvider>
          <AuthProvider>
            <AnalyticsLifecycle />
            <Gate />
            <ToastHost />
            <AiConsentHost />
            <AppLock />
            <AppStatusBar />
          </AuthProvider>
        </ThemeProvider>
      </QueryClientProvider>
    </GestureHandlerRootView>
  );
}

function AppStatusBar() {
  return (
    <StatusBar style={useAppColorScheme() === "dark" ? "light" : "dark"} />
  );
}

export default Sentry.wrap(RootLayout);

const useStyles = createStyleHook((Colors) => ({
  root: {
    flex: 1,
  },
  routeError: {
    flex: 1,
    alignItems: "center",
    justifyContent: "center",
    gap: Spacing.md,
    paddingHorizontal: Spacing.xl,
    backgroundColor: Colors.background,
  },
  routeErrorTitle: {
    ...Typography.title,
    color: Colors.ink,
  },
  routeErrorBody: {
    ...Typography.body,
    textAlign: "center",
    color: Colors.muted,
  },
  routeErrorButton: {
    marginTop: Spacing.sm,
    minWidth: 140,
  },
}));
