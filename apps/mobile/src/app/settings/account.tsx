import { useMutation, useQuery } from "@tanstack/react-query";
import { useRouter } from "expo-router";
import * as WebBrowser from "expo-web-browser";
import { Alert } from "react-native";

import { accountPlanLabel, fetchWorkspacePlan } from "@/auth/account-plan";
import { supabase } from "@/auth/client";
import { accountPageUrl, iosCompanion } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { useTrial } from "@/auth/use-trial";
import { env } from "@/lib/env";
import {
  SettingsError,
  SettingsPage,
  SettingsRow,
} from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Text } from "@/settings/fields";

export default function AccountSettings() {
  const auth = useAuth();
  const trial = useTrial();
  const router = useRouter();
  const accountId = auth.session?.user.id;
  const workspacePlan = useQuery({
    queryKey: ["mobile-account-plan", accountId],
    enabled: Boolean(accountId) && !auth.bypass,
    retry: 1,
    queryFn: async ({ signal }) => {
      const current = await supabase!.auth.getSession();
      const session = current.data.session;
      if (current.error || !session || session.user.id !== accountId)
        throw new Error("Sign in again to refresh your plan.");
      return fetchWorkspacePlan({
        client: supabase!,
        accessToken: session.access_token,
        signal,
      });
    },
  });
  const refresh = useMutation({
    mutationFn: async () => {
      await auth.refreshBilling();
      await workspacePlan.refetch({ throwOnError: true });
    },
  });
  const signOut = useMutation({ mutationFn: auth.signOut });
  const manage = useMutation({
    mutationFn: () => WebBrowser.openBrowserAsync(accountPageUrl(env.appUrl)),
  });
  const deleteAccount = useMutation({
    mutationFn: () =>
      WebBrowser.openBrowserAsync(accountPageUrl(env.appUrl, "danger")),
  });
  const connectedAccounts = useMutation({
    mutationFn: () => {
      if (!accountId)
        throw new Error("Sign in to manage your sign-in methods.");
      const url = new URL(accountPageUrl(env.appUrl));
      url.searchParams.set("account_user_id", accountId);
      url.searchParams.set("section", "connected-accounts");
      url.hash = "connected-accounts";
      return WebBrowser.openBrowserAsync(url.toString());
    },
  });
  return (
    <SettingsPage title="Account">
      <FieldGroup.Section>
        <SettingsRow
          title="Email"
          value={auth.session?.user.email ?? "Not signed in"}
        />
        <SettingsRow
          title="Plan"
          testID="account-plan"
          value={
            auth.bypass
              ? "Local dev"
              : workspacePlan.isPending
                ? "Checking…"
                : workspacePlan.data === undefined
                  ? "Could not verify plan"
                  : accountPlanLabel(auth.billing, workspacePlan.data)
          }
        />
      </FieldGroup.Section>
      {!auth.bypass && (
        <FieldGroup.Section>
          {!iosCompanion &&
            (!auth.billing.isPro || auth.billing.isTrialing) && (
              <SettingsRow
                title="Explore Anarlog Pro"
                onPress={() => router.push("/settings/pro")}
                testID="explore-pro"
              />
            )}
          <FieldGroup.SectionFooter>
            <Text>
              {iosCompanion
                ? auth.billing.isPro
                  ? "Your plan includes cloud sync and Anarlog models."
                  : "Notes and recording are free. Cloud sync and Anarlog models require Anarlog Pro. You can also use your own API keys."
                : auth.billing.isTrialing
                  ? "Your Pro trial includes cloud sync and Anarlog models. After it ends, you can keep using your notes, recording, and your own API keys."
                  : auth.billing.isPro
                    ? "Cloud sync and Anarlog models are included in your subscription."
                    : trial.isFetching
                      ? "Checking your free Pro trial. You can start taking notes and recording now."
                      : "Notes and recording are free. Cloud sync and Anarlog models require an active Pro trial or subscription. You can also use your own API keys."}
            </Text>
          </FieldGroup.SectionFooter>
          {!auth.billing.isPro && trial.error && (
            <SettingsRow
              title="Retry trial activation"
              onPress={() => void trial.refetch()}
            />
          )}
          <SettingsError error={!auth.billing.isPro ? trial.error : null} />
          <SettingsRow
            title={
              iosCompanion ? "Manage account" : "Manage account & subscription"
            }
            onPress={() => manage.mutate()}
          />
          <SettingsRow
            title={
              connectedAccounts.isPending
                ? "Opening connected accounts…"
                : "Connected accounts"
            }
            onPress={() => {
              if (!connectedAccounts.isPending) connectedAccounts.mutate();
            }}
          />
          <SettingsRow
            title={refresh.isPending ? "Refreshing…" : "Refresh plan"}
            onPress={() => refresh.mutate()}
          />
          <SettingsError
            error={
              refresh.error ||
              manage.error ||
              connectedAccounts.error ||
              workspacePlan.error
            }
          />
        </FieldGroup.Section>
      )}
      {!auth.bypass && (
        <FieldGroup.Section>
          <SettingsRow
            title={signOut.isPending ? "Signing out…" : "Sign out"}
            onPress={() =>
              Alert.alert(
                "Sign out of Anarlog?",
                "You'll need to sign in again to use cloud sync and account features. If you remove this device's recovery key, you'll need it, or another signed-in device, to sync again.",
                [
                  { text: "Cancel", style: "cancel" },
                  {
                    text: "Sign out and remove recovery key",
                    style: "destructive",
                    onPress: () => signOut.mutate({ removeRecoveryKey: true }),
                  },
                  { text: "Sign out", onPress: () => signOut.mutate({}) },
                ],
              )
            }
          />
          <SettingsRow
            title="Delete account"
            onPress={() => {
              if (!deleteAccount.isPending) deleteAccount.mutate();
            }}
          />
          <SettingsError error={signOut.error || deleteAccount.error} />
        </FieldGroup.Section>
      )}
      {auth.bypass && (
        <FieldGroup.SectionFooter>
          <Text>This development build works locally without an account.</Text>
        </FieldGroup.SectionFooter>
      )}
    </SettingsPage>
  );
}
