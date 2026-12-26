import { Host, Icon } from "@expo/ui";
import { View, type ColorValue } from "react-native";

export const nativeIcons = {
  back: Icon.select({
    ios: "chevron.left",
    android: import("@expo/material-symbols/arrow_back.xml"),
  }),
  close: Icon.select({
    ios: "xmark",
    android: import("@expo/material-symbols/close.xml"),
  }),
  more: Icon.select({
    ios: "ellipsis",
    android: import("@expo/material-symbols/more_horiz.xml"),
  }),
  "new-note": Icon.select({
    ios: "square.and.pencil",
    android: import("@expo/material-symbols/edit_square.xml"),
  }),
  profile: Icon.select({
    ios: "person",
    android: import("@expo/material-symbols/person.xml"),
  }),
  search: Icon.select({
    ios: "magnifyingglass",
    android: import("@expo/material-symbols/search.xml"),
  }),
  settings: Icon.select({
    ios: "gearshape",
    android: import("@expo/material-symbols/settings.xml"),
  }),
} as const;

export type NativeIconName = keyof typeof nativeIcons;

export function NativeIcon({
  color,
  name,
  size,
}: {
  color: ColorValue;
  name: NativeIconName;
  size: number;
}) {
  return (
    <View pointerEvents="none">
      <Host matchContents>
        <Icon color={color} name={nativeIcons[name]} size={size} />
      </Host>
    </View>
  );
}
