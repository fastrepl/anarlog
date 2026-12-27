import { Icon } from "@expo/ui";
import { useRouter } from "expo-router";

import { useAuth } from "@/auth/context";
import { UserAvatar } from "@/components/user-avatar";
import { SettingsPage } from "@/settings/components";
import {
  SettingsMenuGroup,
  SettingsMenuIcon,
  SettingsMenuLink,
} from "@/settings/menu";

export default function SettingsScreen() {
  const router = useRouter();
  const user = useAuth().session?.user;
  return (
    <SettingsPage title="Settings" layout="menu">
      <SettingsMenuGroup>
        <SettingsMenuLink
          title="Account"
          detail={user?.email}
          leading={<UserAvatar size={28} user={user ?? null} />}
          onPress={() => router.push("/settings/account")}
        />
      </SettingsMenuGroup>
      <SettingsMenuGroup title="App">
        <SettingsMenuLink
          title="Appearance"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "sun.max",
                android: import("@expo/material-symbols/light_mode.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/appearance")}
        />
        <SettingsMenuLink
          title="Help & about"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "questionmark.circle",
                android: import("@expo/material-symbols/help.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/help")}
        />
      </SettingsMenuGroup>
      <SettingsMenuGroup title="Recording & AI">
        <SettingsMenuLink
          title="Recording"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "mic",
                android: import("@expo/material-symbols/mic.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/recording")}
        />
        <SettingsMenuLink
          title="Transcription & summaries"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "text.bubble",
                android: import("@expo/material-symbols/subtitles.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/transcription")}
        />
      </SettingsMenuGroup>
      <SettingsMenuGroup title="Data">
        <SettingsMenuLink
          title="Privacy"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "hand.raised",
                android: import("@expo/material-symbols/privacy_tip.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/privacy")}
        />
        <SettingsMenuLink
          title="Sync & storage"
          leading={
            <SettingsMenuIcon
              name={Icon.select({
                ios: "icloud",
                android: import("@expo/material-symbols/cloud.xml"),
              })}
            />
          }
          onPress={() => router.push("/settings/sync")}
        />
      </SettingsMenuGroup>
    </SettingsPage>
  );
}
