import editNote from "@expo/material-symbols/edit_note.xml";
import waveform from "@expo/material-symbols/graphic_eq.xml";
import summarize from "@expo/material-symbols/summarize.xml";
import {
  Host,
  Icon,
  NavigationBar,
  NavigationBarItem,
  Text,
} from "@expo/ui/jetpack-compose";

import { useAppColorScheme } from "@/settings/theme-provider";

import type { NoteTabBarProps } from "./note-tab-bar";

const icons = { enhanced: summarize, raw: editNote, transcript: waveform };

export function NoteTabBar({ tabs, selectedIndex, onChange }: NoteTabBarProps) {
  const scheme = useAppColorScheme();
  return (
    <Host matchContents={{ vertical: true }} colorScheme={scheme}>
      <NavigationBar>
        {tabs.map(({ key, title }, index) => (
          <NavigationBarItem
            key={key}
            selected={index === selectedIndex}
            onClick={() => onChange(index)}
          >
            <NavigationBarItem.Icon>
              <Icon source={icons[key]} size={24} />
            </NavigationBarItem.Icon>
            <NavigationBarItem.Label>
              <Text>{title}</Text>
            </NavigationBarItem.Label>
          </NavigationBarItem>
        ))}
      </NavigationBar>
    </Host>
  );
}
