import { Platform } from "react-native";

export const iosCompanion = Platform.OS === "ios";

export function accountPageUrl(appUrl: string, section?: "danger") {
  const url = new URL(`${appUrl.replace(/\/+$/, "")}/app/account`);
  if (iosCompanion) url.searchParams.set("client", "ios");
  if (section) url.hash = section;
  return url.toString();
}
