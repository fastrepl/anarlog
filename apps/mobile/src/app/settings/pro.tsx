import { Redirect } from "expo-router";

import { iosCompanion } from "@/auth/companion";
import { useAuth } from "@/auth/context";
import { ProScreen } from "@/auth/screens";

export default function ProSettings() {
  const auth = useAuth();
  if (iosCompanion) return <Redirect href="/settings/account" />;
  return (
    <ProScreen
      billing={auth.billing}
      email={auth.session?.user.email ?? ""}
      onRefreshBilling={auth.refreshBilling}
    />
  );
}
