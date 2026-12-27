import { Ionicons } from "@expo/vector-icons";
import { Image } from "expo-image";
import { ScrollView, StyleSheet, Text, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { useMicrophonePermission } from "@/audio/microphone-permission";
import type { SignInMethod } from "@/auth/sign-in";
import { Button } from "@/components/ui/button";
import {
  ControlSize,
  HEADING_MAX_SCALE,
  Radius,
  Spacing,
  Typography,
} from "@/constants/theme";
import { AccountStep } from "@/onboarding/account-step";
import { ActiveStep, CompletedStep } from "@/onboarding/step";
import { createStyleHook, useColors } from "@/settings/theme-provider";

export function OnboardingScreen({
  signedIn,
  signIn,
  lastSignInMethod,
  trialStarted,
  microphoneSkipped,
  onSkipMicrophone,
  onFinish,
}: {
  signedIn: boolean;
  signIn: (method: SignInMethod) => Promise<void>;
  lastSignInMethod?: SignInMethod | null;
  trialStarted: boolean;
  microphoneSkipped: boolean;
  onSkipMicrophone: () => void;
  onFinish: () => void;
}) {
  const styles = useStyles();

  return (
    <View style={styles.canvas}>
      <View pointerEvents="none" style={styles.art}>
        <Image
          contentFit="cover"
          contentPosition="bottom"
          source={require("../../assets/images/onboarding-background.png")}
          style={styles.artImage}
        />
        <View style={styles.artFade} />
      </View>
      <SafeAreaView style={styles.safeArea}>
        <ScrollView
          alwaysBounceVertical={false}
          contentContainerStyle={styles.content}
        >
          <Text
            accessibilityRole="header"
            maxFontSizeMultiplier={HEADING_MAX_SCALE}
            style={styles.welcome}
            testID="sign-in-screen"
          >
            Welcome to Anarlog
          </Text>
          {signedIn ? (
            <>
              <CompletedStep label="Signed in" />
              {trialStarted && <CompletedStep label="Pro trial started" />}
              <SetupSteps
                microphoneSkipped={microphoneSkipped}
                onSkipMicrophone={onSkipMicrophone}
                onFinish={onFinish}
              />
            </>
          ) : (
            <AccountStep signIn={signIn} lastSignInMethod={lastSignInMethod} />
          )}
        </ScrollView>
      </SafeAreaView>
    </View>
  );
}

function SetupSteps({
  microphoneSkipped,
  onSkipMicrophone,
  onFinish,
}: {
  microphoneSkipped: boolean;
  onSkipMicrophone: () => void;
  onFinish: () => void;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const { permission, request } = useMicrophonePermission();

  if (!permission.data) {
    if (!permission.isError) return null;
  } else if (!permission.data.granted && !microphoneSkipped) {
    const answered = permission.data.status !== "undetermined";
    return (
      <ActiveStep
        key="microphone"
        focusOnMount
        title="Help Anarlog listen to you"
        description={
          answered
            ? "Microphone access is off. You can still write notes, but Anarlog can’t record your meetings."
            : "Anarlog needs the microphone to record and transcribe your meetings."
        }
      >
        <Button
          label={permission.data.canAskAgain ? "Continue" : "Open Settings"}
          leading={
            <View style={styles.microphoneIcon}>
              <Ionicons name="mic" size={16} color={Colors.primaryForeground} />
            </View>
          }
          trailing={
            <Ionicons
              name="arrow-forward"
              size={18}
              color={Colors.primaryForeground}
            />
          }
          disabled={request.isPending}
          onPress={() => request.mutate()}
          size="large"
          testID="onboarding-microphone"
        />
        {answered && (
          <Button
            label="Skip for now"
            variant="outline"
            onPress={onSkipMicrophone}
            size="large"
            testID="onboarding-microphone-skip"
          />
        )}
      </ActiveStep>
    );
  }

  const microphoneReady = permission.data?.granted === true;
  return (
    <>
      <CompletedStep
        label={
          microphoneReady ? "Anarlog can hear your voice" : "Microphone skipped"
        }
        skipped={!microphoneReady}
      />
      <ActiveStep
        key="ready"
        focusOnMount
        title="Ready to go"
        description={
          microphoneReady
            ? "Tap Start listening when your next meeting begins."
            : "Start with a written note. Recording needs microphone access."
        }
      >
        <Button
          label="Open Anarlog"
          onPress={onFinish}
          size="large"
          testID="onboarding-finish"
        />
      </ActiveStep>
    </>
  );
}

const useStyles = createStyleHook((Colors) => ({
  canvas: {
    flex: 1,
    backgroundColor: Colors.background,
  },
  art: {
    position: "absolute",
    right: 0,
    bottom: 0,
    left: 0,
    height: "60%",
  },
  artImage: {
    ...StyleSheet.absoluteFill,
    opacity: 0.28,
  },
  artFade: {
    ...StyleSheet.absoluteFill,
    experimental_backgroundImage: Colors.artFade,
  },
  safeArea: {
    flex: 1,
  },
  content: {
    flexGrow: 1,
    paddingHorizontal: Spacing.lg,
    paddingBottom: Spacing.md,
  },
  welcome: {
    paddingVertical: Spacing.lg,
    ...Typography.display,
    color: Colors.ink,
  },
  microphoneIcon: {
    width: ControlSize.icon,
    height: ControlSize.icon,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: Radius.pill,
    backgroundColor: Colors.primaryOverlay,
  },
}));
