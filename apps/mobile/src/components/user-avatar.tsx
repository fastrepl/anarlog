import type { User } from "@supabase/supabase-js";
import { Image } from "expo-image";
import { useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";

import {
  getProviderProfileImageUrl,
  getProviderProfileName,
} from "@anlg/supabase/profile";

import { useGlass } from "@/components/ui/glass";
import { GlassSurface } from "@/components/ui/glass-surface";
import { NativeIcon } from "@/components/ui/native-icon";
import {
  ControlSize,
  CornerCurve,
  Radius,
  Typography,
} from "@/constants/theme";
import { createStyleHook, useColors } from "@/settings/theme-provider";

function profileInitials(name: string | null): string {
  if (!name) return "";

  const value = name.includes("@") ? (name.split("@")[0] ?? name) : name;
  return value
    .trim()
    .split(/[\s._-]+/)
    .map((part) => Array.from(part)[0] ?? "")
    .filter(Boolean)
    .slice(0, 2)
    .join("")
    .toUpperCase();
}

export function UserAvatar({
  onGlass = false,
  size = 40,
  user,
}: {
  onGlass?: boolean;
  size?: number;
  user: User | null;
}) {
  const styles = useStyles();
  const Colors = useColors();
  const imageUrl = getProviderProfileImageUrl(user);
  const initials = profileInitials(getProviderProfileName(user));

  return (
    <View
      style={[
        styles.avatar,
        !onGlass && styles.avatarSurface,
        { borderRadius: size / 2, height: size, width: size },
      ]}
    >
      {initials ? (
        <Text style={[styles.initials, { fontSize: size * 0.36 }]}>
          {initials}
        </Text>
      ) : (
        <NativeIcon name="profile" size={size * 0.55} color={Colors.ink} />
      )}
      {imageUrl ? <ProviderImage key={imageUrl} imageUrl={imageUrl} /> : null}
    </View>
  );
}

function ProviderImage({ imageUrl }: { imageUrl: string }) {
  const [failed, setFailed] = useState(false);
  if (failed) return null;

  return (
    <Image
      cachePolicy="memory-disk"
      contentFit="cover"
      onError={() => setFailed(true)}
      source={{ uri: imageUrl }}
      style={StyleSheet.absoluteFill}
    />
  );
}

export function UserAvatarButton({
  accessibilityLabel,
  onPress,
  testID,
  user,
  variant = "plain",
}: {
  accessibilityLabel: string;
  onPress: () => void;
  testID?: string;
  user: User | null;
  variant?: "plain" | "glass";
}) {
  const styles = useStyles();
  const glass = useGlass();

  if (variant === "glass" && glass) {
    return (
      <GlassSurface radius={ControlSize.default / 2} style={styles.glass}>
        <Pressable
          accessibilityLabel={accessibilityLabel}
          accessibilityRole="button"
          onPress={onPress}
          testID={testID}
          style={({ pressed }) => [styles.button, pressed && styles.pressed]}
        >
          <UserAvatar onGlass size={ControlSize.default} user={user} />
        </Pressable>
      </GlassSurface>
    );
  }

  return (
    <Pressable
      accessibilityLabel={accessibilityLabel}
      accessibilityRole="button"
      onPress={onPress}
      testID={testID}
      style={({ pressed }) => [styles.button, pressed && styles.pressed]}
    >
      <UserAvatar
        size={process.env.EXPO_OS === "android" ? 32 : undefined}
        user={user}
      />
    </Pressable>
  );
}

const useStyles = createStyleHook((Colors) => ({
  avatar: {
    alignItems: "center",
    justifyContent: "center",
    overflow: "hidden",
    borderCurve: CornerCurve.squircle,
  },
  avatarSurface: {
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: Colors.border,
    backgroundColor: Colors.accentSurface,
  },
  glass: {
    overflow: "hidden",
  },
  initials: {
    ...Typography.captionStrong,
    color: Colors.ink,
  },
  button: {
    width: ControlSize.default,
    height: ControlSize.default,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: Radius.pill,
    borderCurve: CornerCurve.squircle,
  },
  pressed: {
    opacity: 0.72,
  },
}));
