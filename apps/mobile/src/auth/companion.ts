import { Platform } from "react-native";

// On iOS, Anarlog is a free companion to the paid Anarlog service (App Store
// Guidelines 3.1.3(f) and 3.1.3(c)): any signed-in account can read and edit
// its notes, while recording and AI features need Pro. iOS starts no trial and
// shows no prices, purchase prompts, or links to buy.
export const requiresPro = Platform.OS === "ios";

export function proLocked(auth: {
  bypass: boolean;
  billing: { isPro: boolean };
}) {
  return requiresPro && !auth.bypass && !auth.billing.isPro;
}

// The web account page hides plan offers when the iOS app opens it.
export function accountPageUrl(appUrl: string, section?: "danger") {
  const url = new URL(`${appUrl.replace(/\/+$/, "")}/app/account`);
  if (requiresPro) url.searchParams.set("client", "ios");
  if (section) url.hash = section;
  return url.toString();
}
