import editNote from "@expo/material-symbols/edit_note.xml";
import waveform from "@expo/material-symbols/graphic_eq.xml";
import pause from "@expo/material-symbols/pause.xml";
import play from "@expo/material-symbols/play_arrow.xml";
import summarize from "@expo/material-symbols/summarize.xml";
import {
  FilledIconButton,
  Host,
  Icon,
  NavigationBar,
  NavigationBarItem,
  Text,
} from "@expo/ui/jetpack-compose";
import { padding } from "@expo/ui/jetpack-compose/modifiers";

import { useAppColorScheme } from "@/settings/theme-provider";

import type { NoteTabBarProps } from "./note-tab-bar";
import { TranscriptPlayback } from "./transcript-playback";

const icons = { enhanced: summarize, raw: editNote, transcript: waveform };

export function NoteTabBar({
  tabs,
  selectedIndex,
  onChange,
  playback,
}: NoteTabBarProps) {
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
        {playback && (
          <TranscriptPlayback
            key={`${playback.uri}:${playback.createdAt}`}
            source={playback}
          >
            {({ playing, label, toggle }) => (
              <FilledIconButton
                onClick={toggle}
                modifiers={[padding(0, 0, 12, 0)]}
              >
                <Icon
                  source={playing ? pause : play}
                  contentDescription={label}
                  size={24}
                />
              </FilledIconButton>
            )}
          </TranscriptPlayback>
        )}
      </NavigationBar>
    </Host>
  );
}
