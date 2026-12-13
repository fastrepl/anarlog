import { Row, Spacer, useNativeState } from "@expo/ui";
import { useForm } from "@tanstack/react-form";

import { SettingsError, SettingsPage } from "@/settings/components";
import { FieldGroup } from "@/settings/field-group";
import { Button, Text, TextInput } from "@/settings/fields";
import { usePreferenceMutation, usePreferences } from "@/settings/preferences";
import { normalizeDictionary } from "@/settings/preferences-model";

export default function DictionarySettings() {
  const preferences = usePreferences();
  const save = usePreferenceMutation("personalization_dictionary_terms");
  const input = useNativeState("");
  const form = useForm({
    defaultValues: { term: "" },
    onSubmit: async ({ value }) => {
      if (
        !value.term.trim() ||
        value.term.trim().length > 100 ||
        preferences.personalization_dictionary_terms.length >= 100
      )
        return;
      await save.mutateAsync(
        normalizeDictionary([
          ...preferences.personalization_dictionary_terms,
          value.term,
        ]),
      );
      input.value = "";
      form.reset();
    },
  });
  return (
    <SettingsPage title="Dictionary">
      <FieldGroup.Section>
        <TextInput
          value={input}
          placeholder="Name, acronym or term"
          autoCorrect={false}
          onChangeText={(value) => {
            input.value = value;
            form.setFieldValue("term", value);
          }}
          onSubmitEditing={() => {
            void form.handleSubmit().catch(() => {});
          }}
        />
        <form.Subscribe selector={(state) => state.values.term}>
          {(term) => (
            <Button
              label="Add"
              disabled={
                save.isPending ||
                !term.trim() ||
                term.trim().length > 100 ||
                preferences.personalization_dictionary_terms.length >= 100
              }
              onPress={() => {
                void form.handleSubmit().catch(() => {});
              }}
            />
          )}
        </form.Subscribe>
        <FieldGroup.SectionFooter>
          <Text>
            Helps transcription spell names and jargon. Up to 100 terms, 100
            characters each.
          </Text>
        </FieldGroup.SectionFooter>
        <SettingsError error={save.error} />
      </FieldGroup.Section>
      <FieldGroup.Section
        title={`${preferences.personalization_dictionary_terms.length} ${preferences.personalization_dictionary_terms.length === 1 ? "term" : "terms"}`}
      >
        {preferences.personalization_dictionary_terms.length === 0 ? (
          <Text variant="detail">No terms yet</Text>
        ) : (
          preferences.personalization_dictionary_terms.map((term) => (
            <Row key={term} alignment="center">
              <Text variant="label">{term}</Text>
              <Spacer flexible />
              <Button
                label="Remove"
                variant="text"
                disabled={save.isPending}
                onPress={() =>
                  save.mutate(
                    preferences.personalization_dictionary_terms.filter(
                      (value) => value !== term,
                    ),
                  )
                }
              />
            </Row>
          ))
        )}
      </FieldGroup.Section>
    </SettingsPage>
  );
}
