import { BottomSheet, RNHostView } from "@expo/ui";
import { ignoreSafeArea } from "@expo/ui/swift-ui/modifiers";
import { useMutation } from "@tanstack/react-query";
import { Image } from "expo-image";
import * as WebBrowser from "expo-web-browser";
import { useState } from "react";
import {
  Platform,
  Share,
  StyleSheet,
  Switch,
  Text,
  useWindowDimensions,
  View,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import type { BillingInfo } from "@/auth/billing";
import {
  buildMobileBillingReturnUrl,
  parseBillingCallbackUrl,
} from "@/auth/billing-handoff";
import { iosCompanion } from "@/auth/companion";
import { isAppleSignInAvailable, type SignInMethod } from "@/auth/sign-in";
import { Button } from "@/components/ui/button";
import { IconButton } from "@/components/ui/icon-button";
import {
  ArtOpacity,
  CornerCurve,
  Radius,
  Spacing,
  Typography,
  WordmarkSize,
} from "@/constants/theme";
import { captureAnalytics } from "@/lib/analytics";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";
import {
  setUsageDataSharing,
  usePrivacyPreferences,
} from "@/settings/privacy-store";
import {
  createStyleHook,
  useAppColorScheme,
  useColors,
} from "@/settings/theme-provider";

const signInMethods = [
  {
    method: "apple",
    label: "Sign in with Apple",
    iconSource: require("../../assets/images/auth/apple.svg"),
  },
  {
    method: "google",
    label: "Sign in with Google",
    iconSource: require("../../assets/images/auth/google.svg"),
  },
  {
    method: "azure",
    label: "Sign in with Microsoft",
    iconSource: require("../../assets/images/auth/microsoft.svg"),
  },
  {
    method: "github",
    label: "Sign in with GitHub",
    iconSource: require("../../assets/images/auth/github.svg"),
  },
  {
    method: "email",
    label: "Sign in with Email",
    iconSource: require("../../assets/images/auth/email.svg"),
  },
  {
    method: "sso",
    label: "Sign in with SSO",
    iconSource: require("../../assets/images/auth/sso.svg"),
  },
] as const;

const desktopDownloadUrl = "https://anarlog.so/download";
// The web download page leaves out pricing and plan links for the iOS app.
const iosDesktopDownloadUrl = `${desktopDownloadUrl}?client=ios`;
const desktopDownloadSubject = "Set up Anarlog on your computer";
const usageDataCaption =
  "Usage events and error reports. Change anytime in Settings → Privacy.";

async function shareDesktopDownloadLink() {
  try {
    await Share.share(
      Platform.OS === "ios"
        ? { url: iosDesktopDownloadUrl }
        : { title: desktopDownloadSubject, message: desktopDownloadUrl },
      { subject: desktopDownloadSubject },
    );
  } catch (error) {
    captureOperationalError(error, {
      operation: "desktop_link_share",
      tags: { entry_point: "mobile_sign_in" },
    });
  }
}

export function SignInScreen({
  onSignIn,
  busy,
  lastSignInMethod,
}: {
  onSignIn: (method: SignInMethod) => void;
  busy: boolean;
  lastSignInMethod: SignInMethod | null;
}) {
  const styles = useStyles();
  const scheme = useAppColorScheme();
  const [showSignInMethods, setShowSignInMethods] = useState(false);
  const { width } = useWindowDimensions();

  return (
    <View style={styles.signInCanvas}>
      <View pointerEvents="none" style={styles.signInArt}>
        <Image
          contentFit="cover"
          contentPosition="bottom"
          source={require("../../assets/images/onboarding-background.png")}
          style={[StyleSheet.absoluteFill, { opacity: ArtOpacity[scheme] }]}
        />
        <View style={styles.signInArtFade} />
      </View>
      <SafeAreaView style={styles.signInContent}>
        <View style={styles.signInHeader} testID="sign-in-screen">
          <Image
            contentFit="contain"
            source={require("../../assets/images/anarlog-wordmark.png")}
            style={styles.wordmark}
          />
          <Text style={styles.signInTitle}>Start on your computer</Text>
          <Text style={styles.signInCopy}>
            The desktop app turns meetings into notes.
          </Text>
        </View>

        <Button
          label="Send link to my computer"
          onPress={() => void shareDesktopDownloadLink()}
          disabled={busy}
          size="large"
          style={styles.cta}
          testID="send-desktop-link"
        />
        <Button
          label="Sign in"
          variant="outline"
          onPress={() => setShowSignInMethods(true)}
          disabled={busy}
          loading={busy}
          size="large"
          style={styles.cta}
          testID="existing-account"
        />
        {!iosCompanion && (
          <Text
            accessibilityRole="button"
            disabled={busy}
            onPress={() => setShowSignInMethods(true)}
            style={styles.createAccountLink}
            testID="create-account"
          >
            Sign up on this phone
          </Text>
        )}
        <UsageDataSwitch />

        <BottomSheet
          isPresented={showSignInMethods}
          onDismiss={() => setShowSignInMethods(false)}
          modifiers={
            Platform.OS === "ios"
              ? [ignoreSafeArea({ regions: "container", edges: "bottom" })]
              : undefined
          }
          testID="sign-in-methods"
        >
          <RNHostView matchContents>
            <View style={[styles.signInMethodList, { width }]}>
              {signInMethods
                .filter(
                  ({ method }) =>
                    method !== "apple" || isAppleSignInAvailable(Platform.OS),
                )
                .map(({ method, label, iconSource }) => (
                  <SignInMethodButton
                    key={method}
                    method={method}
                    label={label}
                    iconSource={iconSource}
                    onSignIn={onSignIn}
                    disabled={busy}
                    lastSignInMethod={lastSignInMethod}
                  />
                ))}
              <Text style={styles.legalNotice}>
                By signing up, you agree to our{" "}
                <Text
                  accessibilityRole="link"
                  onPress={() =>
                    void WebBrowser.openBrowserAsync("https://anarlog.so/terms")
                  }
                  style={styles.legalLink}
                >
                  Terms of Service
                </Text>{" "}
                and{" "}
                <Text
                  accessibilityRole="link"
                  onPress={() =>
                    void WebBrowser.openBrowserAsync(
                      "https://anarlog.so/privacy",
                    )
                  }
                  style={styles.legalLink}
                >
                  Privacy Policy
                </Text>
                .
              </Text>
            </View>
          </RNHostView>
        </BottomSheet>
      </SafeAreaView>
    </View>
  );
}

function UsageDataSwitch() {
  const styles = useStyles();
  const Colors = useColors();
  const preferences = usePrivacyPreferences();
  const save = useMutation({ mutationFn: setUsageDataSharing });

  return (
    <View style={styles.usageDataRow}>
      <View
        accessibilityElementsHidden
        importantForAccessibility="no-hide-descendants"
        style={styles.usageDataText}
      >
        <Text style={styles.usageDataLabel}>Share usage data</Text>
        <Text style={styles.usageDataCaption}>{usageDataCaption}</Text>
      </View>
      <Switch
        accessibilityLabel="Share usage data"
        accessibilityHint={usageDataCaption}
        value={
          save.isPending
            ? save.variables
            : preferences.analytics || preferences.errorReports
        }
        onValueChange={(enabled) => save.mutate(enabled)}
        disabled={save.isPending}
        trackColor={{ false: Colors.muted, true: Colors.ink }}
        thumbColor={Colors.surface}
        ios_backgroundColor={Colors.muted}
        testID="usage-data-switch"
      />
    </View>
  );
}

function SignInMethodButton({
  method,
  label,
  iconSource,
  onSignIn,
  disabled,
  lastSignInMethod,
}: {
  method: SignInMethod;
  label: string;
  iconSource: number;
  onSignIn: (method: SignInMethod) => void;
  disabled: boolean;
  lastSignInMethod: SignInMethod | null;
}) {
  const styles = useStyles();
  const isLastUsed = method === lastSignInMethod;

  return (
    <View
      style={[
        styles.signInMethodContainer,
        isLastUsed && styles.signInMethodLastUsed,
      ]}
    >
      <Button
        label={label}
        onPress={() => onSignIn(method)}
        disabled={disabled}
        leading={<ProviderIcon source={iconSource} />}
        variant="outline"
        style={styles.signInMethod}
        testID={`sign-in-${method}`}
      />
      {isLastUsed && (
        <View
          pointerEvents="none"
          style={styles.lastUsedBadge}
          testID={`last-used-${method}`}
        >
          <Text style={styles.lastUsedLabel}>Last used</Text>
        </View>
      )}
    </View>
  );
}

function ProviderIcon({ source }: { source: number }) {
  const styles = useStyles();
  return (
    <Image contentFit="contain" source={source} style={styles.providerIcon} />
  );
}

export function ProScreen({
  billing,
  email,
  onRefreshBilling,
  onClose,
}: {
  billing: BillingInfo;
  email: string;
  onRefreshBilling: () => Promise<boolean>;
  onClose: () => void;
}) {
  const styles = useStyles();
  const [accessPending, setAccessPending] = useState(false);

  useMountEffect(() => {
    captureAnalytics("paywall_viewed", {
      entry_point: "mobile_settings",
      feature: "cloud_and_models",
    });
  });

  const refreshAccess = async (checkoutType: "trial" | "paid" | "unknown") => {
    const unlocked = await onRefreshBilling();
    if (unlocked) {
      setAccessPending(false);
      captureAnalytics("mobile_access_unlocked", {
        entry_point: "mobile_checkout",
        checkout_type: checkoutType,
      });
    } else {
      setAccessPending(true);
      captureAnalytics("billing_refresh_pending", {
        entry_point: "mobile_checkout",
        checkout_type: checkoutType,
      });
    }
  };

  const checkout = useMutation({
    mutationFn: async () => {
      if (accessPending) {
        await refreshAccess("unknown");
        return;
      }

      captureAnalytics("upgrade_clicked", {
        target_plan: "pro",
        period: "monthly",
        source: "mobile",
      });
      const result = await WebBrowser.openAuthSessionAsync(
        `${env.appUrl.replace(/\/+$/, "")}/app/checkout?period=monthly&source=mobile&scheme=${env.appScheme}`,
        buildMobileBillingReturnUrl(env.appScheme),
      );
      if (result.type !== "success") return;

      const callback = parseBillingCallbackUrl(result.url, env.appScheme);
      if (!callback) {
        throw new Error("Invalid billing callback URL");
      }
      if (callback.checkout === "canceled" || callback.checkout === "failed") {
        captureAnalytics(`checkout_${callback.checkout}`, {
          checkout_type: callback.checkoutType ?? "unknown",
          entry_source: callback.source,
        });
        return;
      }

      const checkoutType = callback.checkout ?? "unknown";
      captureAnalytics("checkout_returned", {
        checkout_type: checkoutType,
        entry_source: callback.source,
      });
      await refreshAccess(checkoutType);
    },
    onError: (error) => {
      captureOperationalError(error, {
        operation: "billing_checkout_open",
        tags: { entry_point: "mobile_settings" },
      });
    },
  });

  return (
    <SafeAreaView style={styles.safeArea}>
      <IconButton accessibilityLabel="Back" icon="back" onPress={onClose} />
      <View style={styles.body}>
        <View style={styles.titleRow}>
          <Text style={styles.paywallTitle}>More with Anarlog Pro</Text>
          <View style={styles.accentDot} />
        </View>
        <Text style={styles.copy}>
          Sync across your devices and use Anarlog models for transcription and
          summaries. New users get a free two-week trial, shared with desktop.
        </Text>
        <Text style={styles.trialLine}>
          After your trial, your notes and recordings stay on this device.
          Subscribe to keep sync and Anarlog models, or use your own API keys.
        </Text>
        {accessPending && (
          <Text style={styles.pendingCopy}>
            Your plan changed. Sync and model access are still updating.
          </Text>
        )}
        {billing.plan === "trial" && billing.trialDaysRemaining !== null && (
          <Text style={styles.trialLine}>
            Trial: {billing.trialDaysRemaining} days left
          </Text>
        )}
      </View>

      <Button
        label={accessPending ? "Refresh access" : "View plans"}
        onPress={() => {
          if (!checkout.isPending) checkout.mutate();
        }}
        disabled={checkout.isPending}
        loading={checkout.isPending}
        size="large"
        style={styles.cta}
      />

      <View style={styles.footer}>
        <Text style={styles.footerEmail} numberOfLines={1}>
          {email}
        </Text>
      </View>
    </SafeAreaView>
  );
}

const useStyles = createStyleHook((Colors) => ({
  safeArea: {
    flex: 1,
    backgroundColor: Colors.background,
    paddingHorizontal: Spacing.lg,
  },
  body: {
    flex: 1,
    justifyContent: "center",
  },
  signInCanvas: {
    flex: 1,
    backgroundColor: Colors.background,
  },
  signInArt: {
    position: "absolute",
    right: 0,
    bottom: 0,
    left: 0,
    height: "70%",
  },
  signInArtFade: {
    ...StyleSheet.absoluteFill,
    experimental_backgroundImage: Colors.artFade,
  },
  signInContent: {
    flex: 1,
    paddingHorizontal: Spacing.lg,
  },
  signInHeader: {
    flex: 1,
    gap: Spacing.sm,
    paddingTop: Spacing.md,
  },
  wordmark: {
    ...WordmarkSize,
    marginBottom: Spacing.lg,
    tintColor: Colors.ink,
  },
  signInTitle: {
    ...Typography.largeTitle,
    color: Colors.ink,
  },
  signInCopy: {
    ...Typography.body,
    color: Colors.muted,
  },
  createAccountLink: {
    alignSelf: "center",
    marginBottom: Spacing.md,
    paddingVertical: Spacing.xs,
    ...Typography.label,
    color: Colors.muted,
    textDecorationLine: "underline",
  },
  usageDataRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.md,
    marginBottom: Spacing.sm,
  },
  usageDataText: {
    flex: 1,
    gap: Spacing.xs,
  },
  usageDataLabel: {
    ...Typography.label,
    color: Colors.ink,
  },
  usageDataCaption: {
    ...Typography.caption,
    color: Colors.muted,
  },
  signInMethodList: {
    gap: Spacing.sm,
    paddingHorizontal: Spacing.md,
    paddingBottom: Spacing.md,
  },
  signInMethodContainer: {
    position: "relative",
    width: "100%",
  },
  signInMethodLastUsed: {
    paddingTop: Spacing.xs,
  },
  signInMethod: {
    width: "100%",
  },
  lastUsedBadge: {
    position: "absolute",
    top: 0,
    right: Spacing.md,
    paddingHorizontal: Spacing.sm,
    paddingVertical: 1,
    borderWidth: 2,
    borderColor: Colors.surface,
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.ink,
  },
  lastUsedLabel: {
    ...Typography.captionStrong,
    color: Colors.inkInverse,
  },
  providerIcon: {
    width: 18,
    height: 18,
  },
  legalNotice: {
    alignSelf: "center",
    maxWidth: 320,
    marginTop: Spacing.sm,
    ...Typography.caption,
    color: Colors.muted,
    textAlign: "center",
  },
  legalLink: {
    color: Colors.muted,
    textDecorationLine: "underline",
  },
  titleRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.sm,
  },
  paywallTitle: {
    flexShrink: 1,
    ...Typography.title,
    color: Colors.ink,
  },
  accentDot: {
    width: 12,
    height: 12,
    borderRadius: 6,
    borderCurve: CornerCurve.squircle,
    backgroundColor: Colors.accent,
  },
  copy: {
    marginTop: Spacing.md,
    ...Typography.body,
    color: Colors.muted,
  },
  trialLine: {
    marginTop: Spacing.md,
    ...Typography.caption,
    color: Colors.muted,
  },
  pendingCopy: {
    marginTop: Spacing.md,
    ...Typography.caption,
    color: Colors.alertForeground,
  },
  cta: {
    marginBottom: Spacing.md,
  },
  footer: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: Spacing.md,
    marginBottom: Spacing.lg,
  },
  footerEmail: {
    flexShrink: 1,
    ...Typography.caption,
    color: Colors.muted,
  },
}));
