import { Text } from "@/settings/fields";
import { useColors } from "@/settings/theme-provider";

export function SettingsError({ error }: { error: unknown }) {
  const Colors = useColors();
  if (!error) return null;
  return (
    <Text variant="detail" textStyle={{ color: Colors.alertForeground }}>
      Couldn’t complete that. Try again.
    </Text>
  );
}
