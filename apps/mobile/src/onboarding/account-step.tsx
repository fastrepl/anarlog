import { BottomSheet, RNHostView } from "@expo/ui";
import { ignoreSafeArea } from "@expo/ui/swift-ui/modifiers";
import { useMutation } from "@tanstack/react-query";
import { Image } from "expo-image";
import * as WebBrowser from "expo-web-browser";
import { useState } from "react";
import {
  Platform,
  Share,
  Switch,
  Text,
  useWindowDimensions,
  View,
} from "react-native";

import { iosCompanion } from "@/auth/companion";
import { isAppleSignInAvailable, type SignInMethod } from "@/auth/sign-in";
import { Button } from "@/components/ui/button";
import { CornerCurve, Radius, Spacing, Typography } from "@/constants/theme";
import { captureOperationalError } from "@/lib/error-reporting";
import { ActiveStep } from "@/onboarding/step";
import {
  setUsageDataSharing,
  usePrivacyPreferences,
} from "@/settings/privacy-store";
import { createStyleHook, useColors } from "@/settings/theme-provider";

const signInMethods = [
  {
    method: "apple",
    label: "Sign in with Apple",
    iconSource: require("../../assets/images/auth/apple.svg"),
    monochrome: true,
  },
  {
    method: "google",
    label: "Sign in with Google",
    iconSource: require("../../assets/images/auth/google.svg"),
    monochrome: false,
  },
  {
    method: "azure",
    label: "Sign in with Microsoft",
    iconSource: require("../../assets/images/auth/microsoft.svg"),
    monochrome: false,
  },
  {
    method: "github",
    label: "Sign in with GitHub",
    iconSource: require("../../assets/images/auth/github.svg"),
    monochrome: true,
  },
  {
    method: "email",
    label: "Sign in with Email",
    iconSource: require("../../assets/images/auth/email.svg"),
    monochrome: true,
  },
  {
    method: "sso",
    label: "Sign in with SSO",
    iconSource: require("../../assets/images/auth/sso.svg"),
    monochrome: true,
  },
] as const;

const SHEET_MAX_SCALE = 1.6;
const desktopDownloadUrl = "https://anarlog.so/download";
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

export function AccountStep({
  signIn,
  lastSignInMethod,
}: {
  signIn: (method: SignInMethod) => Promise<void>;
  lastSignInMethod?: SignInMethod | null;
}) {
  const styles = useStyles();
  const [showSignInMethods, setShowSignInMethods] = useState(false);
  const { width } = useWindowDimensions();
  const attempt = useMutation({ mutationFn: signIn });
  const busy = attempt.isPending;

  const openSignInMethods = () => {
    attempt.reset();
    setShowSignInMethods(true);
  };

  return (
    <ActiveStep
      title="Start on your computer"
      description="The desktop app turns meetings into notes."
    >
      <Button
        label="Send link to my computer"
        onPress={() => void shareDesktopDownloadLink()}
        disabled={busy}
        size="large"
        testID="send-desktop-link"
      />
      <Button
        label="Sign in"
        variant="outline"
        onPress={openSignInMethods}
        disabled={busy}
        loading={busy}
        size="large"
        testID="existing-account"
      />
      {!iosCompanion && (
        <Button
          label="Sign up on this phone"
          variant="ghost"
          onPress={openSignInMethods}
          disabled={busy}
          testID="create-account"
        />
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
            {attempt.isError && (
              <Text
                accessibilityLiveRegion="polite"
                accessibilityRole="alert"
                style={styles.error}
                testID="sign-in-error"
              >
                Couldn’t sign in. Please try again.
              </Text>
            )}
            {signInMethods
              .filter(
                ({ method }) =>
                  method !== "apple" || isAppleSignInAvailable(Platform.OS),
              )
              .map(({ method, label, iconSource, monochrome }) => (
                <SignInMethodButton
                  key={method}
                  method={method}
                  label={label}
                  iconSource={iconSource}
                  monochrome={monochrome}
                  onSignIn={attempt.mutate}
                  disabled={busy}
                  lastSignInMethod={lastSignInMethod}
                />
              ))}
            <Text
              maxFontSizeMultiplier={SHEET_MAX_SCALE}
              style={styles.legalNotice}
            >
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
                  void WebBrowser.openBrowserAsync("https://anarlog.so/privacy")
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
    </ActiveStep>
  );
}

function UsageDataSwitch() {
  const styles = useStyles();
  const Colors = useColors();
  const preferences = usePrivacyPreferences();
  const save = useMutation({ mutationFn: setUsageDataSharing });
  const enabled = save.isPending
    ? save.variables
    : preferences.analytics || preferences.errorReports;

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
        value={enabled}
        onValueChange={(next) => save.mutate(next)}
        disabled={save.isPending}
        trackColor={{ false: Colors.border, true: Colors.primary }}
        thumbColor={enabled ? Colors.primaryForeground : Colors.muted}
        ios_backgroundColor={Colors.border}
        testID="usage-data-switch"
      />
    </View>
  );
}

function SignInMethodButton({
  method,
  label,
  iconSource,
  monochrome,
  onSignIn,
  disabled,
  lastSignInMethod,
}: {
  method: SignInMethod;
  label: string;
  iconSource: number;
  monochrome: boolean;
  onSignIn: (method: SignInMethod) => void;
  disabled: boolean;
  lastSignInMethod?: SignInMethod | null;
}) {
  const styles = useStyles();
  const Colors = useColors();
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
        leading={
          <Image
            contentFit="contain"
            source={iconSource}
            style={styles.providerIcon}
            tintColor={monochrome ? Colors.ink : undefined}
          />
        }
        maxFontSizeMultiplier={SHEET_MAX_SCALE}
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

const useStyles = createStyleHook((Colors) => ({
  usageDataRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: Spacing.md,
    marginTop: Spacing.sm,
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
    color: Colors.ink,
  },
  signInMethodList: {
    gap: Spacing.sm,
    paddingHorizontal: Spacing.md,
    paddingBottom: Spacing.md,
  },
  error: {
    ...Typography.label,
    color: Colors.alertForeground,
    textAlign: "center",
    marginBottom: Spacing.xs,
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
}));
