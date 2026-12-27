import { useMutation } from "@tanstack/react-query";
import * as WebBrowser from "expo-web-browser";
import { useState } from "react";
import { ScrollView, Text, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";

import type { BillingInfo } from "@/auth/billing";
import {
  buildMobileBillingReturnUrl,
  parseBillingCallbackUrl,
} from "@/auth/billing-handoff";
import { Button } from "@/components/ui/button";
import { ControlSize, Spacing, Typography } from "@/constants/theme";
import { captureAnalytics } from "@/lib/analytics";
import { env } from "@/lib/env";
import { captureOperationalError } from "@/lib/error-reporting";
import { useMountEffect } from "@/lib/use-mount-effect";
import { SettingsHeader } from "@/settings/components";
import { SettingsMenuGroup } from "@/settings/menu";
import { createStyleHook } from "@/settings/theme-provider";

export function ProScreen({
  billing,
  email,
  onRefreshBilling,
}: {
  billing: BillingInfo;
  email: string;
  onRefreshBilling: () => Promise<boolean>;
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
      <SettingsHeader title="More with Anarlog Pro" />
      <ScrollView style={styles.scroll} contentContainerStyle={styles.content}>
        <SettingsMenuGroup>
          <View style={styles.row}>
            <Text style={styles.copy}>
              Sync across your devices and use Anarlog models for transcription
              and summaries. New users get a free two-week trial, shared with
              desktop.
            </Text>
          </View>
          <View style={styles.row}>
            <Text style={styles.detail}>
              After your trial, your notes and recordings stay on this device.
              Subscribe to keep sync and Anarlog models, or use your own API
              keys.
            </Text>
          </View>
          {accessPending && (
            <View style={styles.row}>
              <Text style={styles.pending}>
                Your plan changed. Sync and model access are still updating.
              </Text>
            </View>
          )}
          {billing.plan === "trial" && billing.trialDaysRemaining !== null && (
            <View style={styles.row}>
              <Text style={styles.trial}>
                Trial: {billing.trialDaysRemaining} days left
              </Text>
            </View>
          )}
        </SettingsMenuGroup>
      </ScrollView>
      <View style={styles.footer}>
        <Button
          label={accessPending ? "Refresh access" : "View plans"}
          onPress={() => {
            if (!checkout.isPending) checkout.mutate();
          }}
          disabled={checkout.isPending}
          loading={checkout.isPending}
          size="large"
        />
        <Text style={styles.email} numberOfLines={1}>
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
  },
  scroll: {
    flex: 1,
  },
  content: {
    paddingHorizontal: Spacing.md,
    paddingTop: Spacing.sm,
    paddingBottom: Spacing.lg,
  },
  row: {
    justifyContent: "center",
    minHeight: ControlSize.row,
    paddingHorizontal: Spacing.md,
    paddingVertical: Spacing.compact,
  },
  copy: {
    ...Typography.body,
    color: Colors.ink,
  },
  detail: {
    ...Typography.caption,
    color: Colors.muted,
  },
  pending: {
    ...Typography.caption,
    color: Colors.alertForeground,
  },
  trial: {
    ...Typography.label,
    color: Colors.ink,
  },
  footer: {
    paddingHorizontal: Spacing.md,
    paddingTop: Spacing.sm,
    paddingBottom: Spacing.lg,
    gap: Spacing.md,
  },
  email: {
    ...Typography.caption,
    color: Colors.muted,
    textAlign: "center",
  },
}));
