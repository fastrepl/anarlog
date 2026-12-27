import type { IconName } from "@expo/ui";
import { Host, Icon } from "@expo/ui";
import {
  font,
  listSectionSpacing,
  scrollContentBackground,
} from "@expo/ui/swift-ui/modifiers";
import { useRouter } from "expo-router";
import type { ReactNode } from "react";
import {
  Platform,
  ScrollView,
  Text,
  useWindowDimensions,
  View,
} from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import { IconButton } from "@/components/ui/icon-button";
import { PAGE_TITLE_MAX_SCALE, Spacing, Typography } from "@/constants/theme";
import { FieldGroup } from "@/settings/field-group";
import { ListItem, Text as NativeText } from "@/settings/fields";
import {
  createStyleHook,
  useAppColorScheme,
  useColors,
} from "@/settings/theme-provider";

const STACKED_VALUE_SCALE = 1.35;

export { SettingsError } from "@/settings/error";

export function SettingsHeader({ title }: { title: string }) {
  const styles = useStyles();
  const router = useRouter();
  return (
    <View style={styles.header}>
      <IconButton
        accessibilityLabel="Back"
        icon="back"
        iconSize={22}
        onPress={() =>
          router.canGoBack() ? router.back() : router.replace("/")
        }
        tone="muted"
      />
      <Text
        accessibilityRole="header"
        maxFontSizeMultiplier={PAGE_TITLE_MAX_SCALE}
        style={styles.title}
      >
        {title}
      </Text>
    </View>
  );
}

export function SettingsPage({
  title,
  children,
  layout = "form",
}: {
  title: string;
  children: ReactNode;
  layout?: "form" | "menu";
}) {
  const styles = useStyles();
  const Colors = useColors();
  const colorScheme = useAppColorScheme();
  return (
    <SafeAreaView style={styles.page}>
      <SettingsHeader title={title} />
      {layout === "menu" ? (
        <ScrollView contentContainerStyle={styles.menu}>{children}</ScrollView>
      ) : (
        <Host
          style={styles.form}
          colorScheme={colorScheme}
          seedColor={Colors.ink}
          ignoreSafeArea="all"
        >
          <FieldGroup
            style={{ backgroundColor: Colors.background }}
            modifiers={
              Platform.OS === "ios"
                ? [
                    scrollContentBackground("hidden"),
                    listSectionSpacing(Spacing.lg),
                    font({ textStyle: "subheadline" }),
                  ]
                : undefined
            }
          >
            {children}
          </FieldGroup>
        </Host>
      )}
    </SafeAreaView>
  );
}

export function SettingsRow({
  title,
  value,
  mono,
  description,
  icon,
  onPress,
  testID,
}: {
  title: string;
  value?: string;
  mono?: boolean;
  description?: string;
  icon?: IconName;
  onPress?: () => void;
  testID?: string;
}) {
  const Colors = useColors();
  const stacked = useWindowDimensions().fontScale >= STACKED_VALUE_SCALE;
  const valueText = value ? (
    <NativeText variant={mono ? "meta" : "detail"}>{value}</NativeText>
  ) : undefined;
  const valueBelow = onPress ? !description : stacked;
  return (
    <ListItem
      onPress={onPress}
      testID={testID}
      leading={
        icon ? <Icon name={icon} size={20} color={Colors.muted} /> : undefined
      }
      supportingText={
        description || (valueBelow && value) ? (
          <>
            {description && (
              <NativeText variant="detail">{description}</NativeText>
            )}
            {valueBelow && valueText}
          </>
        ) : undefined
      }
      trailing={
        onPress ? (
          <Icon
            name={Icon.select({
              ios: "chevron.right",
              android: import("@expo/material-symbols/chevron_right.xml"),
            })}
            size={14}
            color={Colors.muted}
          />
        ) : valueBelow ? undefined : (
          valueText
        )
      }
    >
      <NativeText variant="label">{title}</NativeText>
    </ListItem>
  );
}

const useStyles = createStyleHook((Colors) => ({
  page: { flex: 1, backgroundColor: Colors.background },
  header: {
    alignItems: "flex-start",
    paddingHorizontal: Spacing.xs,
    paddingTop: Spacing.sm,
    paddingBottom: Spacing.sm,
  },
  title: {
    ...Typography.heading,
    marginHorizontal: Spacing.compact,
    color: Colors.ink,
  },
  form: { flex: 1 },
  menu: {
    paddingHorizontal: Spacing.md,
    paddingTop: Spacing.sm,
    paddingBottom: Spacing.lg,
    gap: Spacing.lg,
  },
}));
