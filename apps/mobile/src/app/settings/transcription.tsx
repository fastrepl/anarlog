import { Row, Spacer } from "@expo/ui";
import { useRouter } from "expo-router";

import {
  SettingsError,
  SettingsPage,
  SettingsRow,
} from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Picker, Text } from "@/settings/fields";
import { LANGUAGE_CODES, languageName } from "@/settings/languages";
import { usePreferenceMutation, usePreferences } from "@/settings/preferences";

export default function TranscriptionSettings() {
  const router = useRouter();
  const preferences = usePreferences();
  const language = usePreferenceMutation("ai_language");
  const languages = [
    ...new Set([preferences.ai_language, ...LANGUAGE_CODES]),
  ].sort((a, b) => languageName(a).localeCompare(languageName(b)));
  return (
    <SettingsPage title="Transcription & summaries">
      <FieldGroup.Section>
        <SettingsRow
          title="Transcription provider"
          onPress={() => router.push("/settings/transcription-provider")}
        />
        <SettingsRow
          title="Summary provider"
          onPress={() => router.push("/settings/summary-provider")}
        />
      </FieldGroup.Section>
      <FieldGroup.Section title="Language">
        <Row alignment="center">
          <Text variant="label">Main language</Text>
          <Spacer flexible />
          <Picker
            selectedValue={preferences.ai_language}
            onValueChange={(value) => language.mutate(value)}
            enabled={!language.isPending}
          >
            {languages.map((code) => (
              <Picker.Item key={code} value={code} label={languageName(code)} />
            ))}
          </Picker>
        </Row>
        <SettingsRow
          title="Other languages"
          value={
            preferences.spoken_languages
              .filter((code) => code !== preferences.ai_language)
              .map(languageName)
              .join(", ") || undefined
          }
          onPress={() => router.push("/settings/languages")}
        />
        <SettingsRow
          title="Dictionary"
          value={
            preferences.personalization_dictionary_terms.length > 0
              ? `${preferences.personalization_dictionary_terms.length} ${preferences.personalization_dictionary_terms.length === 1 ? "term" : "terms"}`
              : undefined
          }
          mono
          onPress={() => router.push("/settings/dictionary")}
        />
        <FieldGroup.SectionFooter>
          <Text>Used for transcription and summaries.</Text>
        </FieldGroup.SectionFooter>
        <SettingsError error={language.error} />
      </FieldGroup.Section>
    </SettingsPage>
  );
}
