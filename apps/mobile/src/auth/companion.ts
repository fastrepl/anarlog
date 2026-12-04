import { Platform } from "react-native";

// On iOS, Anarlog is a free companion to the paid Anarlog service (App Store
// Guidelines 3.1.3(f) and 3.1.3(c)). Plans gate the same features as on every
// platform: notes, recording, and AI through the user's own provider keys or
// subscriptions are free, while Anarlog Cloud models and cloud sync need Pro.
// iOS starts no trial and shows no prices, purchase prompts, or links to buy.
export const iosCompanion = Platform.OS === "ios";

// The web account page hides plan offers when the iOS app opens it.
export function accountPageUrl(appUrl: string, section?: "danger") {
  const url = new URL(`${appUrl.replace(/\/+$/, "")}/app/account`);
  if (iosCompanion) url.searchParams.set("client", "ios");
  if (section) url.hash = section;
  return url.toString();
}
