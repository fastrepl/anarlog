import { useLocalSearchParams } from "expo-router";

import { parseAutoListenParam } from "@/note/recording-consent";
import { NoteScreen } from "@/note/screen";

export default function NoteRoute() {
  const { id, listen } = useLocalSearchParams<{
    id: string;
    listen?: string;
  }>();
  return (
    <NoteScreen
      key={id}
      id={id}
      autoListen={parseAutoListenParam(listen)}
    />
  );
}
