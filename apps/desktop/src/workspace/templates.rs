use std::{cmp::Ordering, sync::Arc};

use desktop_runtime::{Reply, Result, RuntimeHandle};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    mutations::{failure, statement, transaction},
    resource_list::Glyph,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Section {
    pub title: Arc<str>,
    pub description: Arc<str>,
}

#[derive(Debug)]
pub struct StoredTemplate {
    pub sections: Vec<Section>,
    pub targets: Vec<Arc<str>>,
    pub warnings: Vec<Arc<str>>,
    pub raw_sections: Arc<str>,
    pub raw_targets: Arc<str>,
}

impl StoredTemplate {
    pub fn decode(raw_sections: Arc<str>, raw_targets: Arc<str>) -> Self {
        let sections = decode_sections(&raw_sections);
        let targets = decode_targets(&raw_targets);
        let mut warnings = Vec::new();
        if let Err(error) = &sections {
            warnings.push(error.clone());
        }
        if let Err(error) = &targets {
            warnings.push(error.clone());
        }
        Self {
            sections: sections.unwrap_or_default(),
            targets: targets.unwrap_or_default(),
            warnings,
            raw_sections,
            raw_targets,
        }
    }
}

pub(crate) fn decode_sections(raw: &str) -> std::result::Result<Vec<Section>, Arc<str>> {
    let value = super::mutations::decode_json_text(raw)
        .map_err(|error| Arc::<str>::from(error.to_string()))?;
    let rows = value
        .as_array()
        .ok_or_else(|| Arc::from("Sections must be an array; stored data is preserved."))?;
    let mut sections = Vec::new();
    for row in rows {
        if let Some(title) = row.as_str() {
            if !title.trim().is_empty() {
                sections.push(Section {
                    title: title.trim().into(),
                    description: "".into(),
                });
            }
        } else {
            let title = row.get("title").and_then(Value::as_str).ok_or_else(|| {
                Arc::from("A stored section has an invalid title; stored data is preserved.")
            })?;
            let description =
                match row.get("description") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(description)) => description,
                    _ => return Err(
                        "A stored section has an invalid description; stored data is preserved."
                            .into(),
                    ),
                };
            sections.push(Section {
                title: title.trim().into(),
                description: description.into(),
            });
        }
    }
    Ok(sections)
}

fn decode_targets(raw: &str) -> std::result::Result<Vec<Arc<str>>, Arc<str>> {
    if raw.is_empty() || raw == "null" {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| Arc::from(format!("Invalid stored targets: {error}")))?;
    if let Some(target) = value.as_str() {
        return Ok(if target.trim().is_empty() {
            vec![]
        } else {
            vec![target.trim().into()]
        });
    }
    let targets = value
        .as_array()
        .ok_or_else(|| Arc::from("Targets must be strings; stored data is preserved."))?;
    Ok(targets
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .map(Into::into)
        .collect())
}

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%SZ','now')";

#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    pub id: Arc<str>,
    pub title: Arc<str>,
    pub description: Arc<str>,
    pub pinned: bool,
    pub pin_order: Option<i64>,
    pub category: Arc<str>,
    pub icon: Glyph,
    pub sections: Vec<Section>,
    pub targets: Vec<Arc<str>>,
    pub warnings: Vec<Arc<str>>,
}

impl Template {
    pub fn localized_display_title(&self, cx: &gpui::App) -> &str {
        match self.title.trim() {
            "" => crate::i18n::t("Untitled", cx),
            title => title,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Library {
    pub templates: Vec<Template>,
    pub default_id: Arc<str>,
    pub auto_customized: bool,
    pub auto_format: Arc<str>,
}

pub const LIBRARY_SQL: &str =
    "SELECT 'template' AS kind, id, title, description, pinned, pin_order,
        category, icon_json, targets_json, sections_json FROM templates
    UNION ALL
    SELECT 'setting', id, value_json, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        FROM app_settings WHERE id IN ('selected_template_id', 'auto_summary_prompt')
    ORDER BY 2 LIMIT 2000";

fn text(row: &Value, key: &str) -> Arc<str> {
    row[key].as_str().unwrap_or_default().into()
}

fn setting(rows: &[Value], id: &str) -> String {
    rows.iter()
        .find(|row| row["kind"] == "setting" && row["id"] == id)
        .and_then(|row| row["title"].as_str())
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .unwrap_or_default()
}

pub fn decode_library(rows: &[Value]) -> Library {
    let templates = rows
        .iter()
        .filter(|row| row["kind"] == "template")
        .map(|row| {
            let stored =
                StoredTemplate::decode(text(row, "sections_json"), text(row, "targets_json"));
            Template {
                id: text(row, "id"),
                title: text(row, "title"),
                description: text(row, "description"),
                pinned: row["pinned"].as_i64().is_some_and(|pinned| pinned != 0)
                    || row["pinned"] == true,
                pin_order: row["pin_order"].as_i64(),
                category: text(row, "category"),
                icon: Glyph::template(row["icon_json"].as_str().unwrap_or_default()),
                sections: stored.sections,
                targets: stored.targets,
                warnings: stored.warnings,
            }
        })
        .collect();
    Library {
        templates,
        default_id: setting(rows, "selected_template_id").into(),
        auto_customized: !setting(rows, "auto_summary_prompt").trim().is_empty(),
        auto_format: setting(rows, "auto_summary_prompt").into(),
    }
}

fn normalize_format(value: &str) -> String {
    value.replace("\r\n", "\n").trim().to_owned()
}

fn normalize_format_override(value: &str) -> String {
    const PREAMBLE: &str = "For structure, formatting, tone, and emphasis, these instructions take precedence over the Format Requirements. They do not override the requirements to stay accurate, use only the provided source material, and return only the summary.";
    let normalized = normalize_format(value);
    if !normalized.contains("# General Instructions") || !normalized.contains("# About Notes") {
        return normalized;
    }
    let section = |heading: &str| {
        let lines: Vec<&str> = normalized.split('\n').collect();
        let start = lines.iter().position(|line| line.trim() == heading)? + 1;
        let end = lines[start..]
            .iter()
            .position(|line| line.trim_start().starts_with("# "))
            .map_or(lines.len(), |offset| start + offset);
        Some(lines[start..end].join("\n").trim().to_owned())
    };
    let Some(requirements) = section("# Format Requirements") else {
        return normalized;
    };
    let custom = section("# Custom Summary Instructions")
        .map(|custom| custom.replacen(PREAMBLE, "", 1).trim().to_owned())
        .filter(|custom| !custom.is_empty());
    [Some(requirements), custom]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn auto_format(stored: &str, default: &str) -> String {
    let stored = normalize_format_override(stored);
    if !stored.is_empty() && stored != normalize_format(default) {
        stored
    } else {
        default.to_owned()
    }
}

pub fn stored_format(source: &str, default: &str) -> std::result::Result<String, String> {
    stored_format_for_locale(source, default, crate::i18n::SOURCE_LOCALE)
}

pub fn stored_format_for_locale(
    source: &str,
    default: &str,
    locale: &'static str,
) -> std::result::Result<String, String> {
    let normalized = normalize_format(source);
    if normalized.is_empty() {
        return Err(crate::i18n::t_for(locale, "Summary format cannot be empty.").into());
    }
    let stored = if normalized == normalize_format(default) {
        String::new()
    } else {
        normalized
    };
    anlg_template_app::render(anlg_template_app::Template::EnhanceSystem(
        anlg_template_app::EnhanceSystem {
            language: Some("en".into()),
            format_override: stored.clone(),
            dictionary_terms: Vec::new(),
            brief: false,
        },
    ))
    .map_err(|error| error.to_string())?;
    Ok(stored)
}

pub fn save_auto_format(runtime: &RuntimeHandle, stored: String) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        transaction(
            &services.executor,
            vec![statement(
                "INSERT INTO app_settings (id,value_json,updated_at) VALUES ('auto_summary_prompt',?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))
                    ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at"
                    .into(),
                vec![json!(json!(stored).to_string())],
                Some(1),
            )],
        )
        .await
    })
}

fn locale_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| b.cmp(a))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Sort {
    #[default]
    AToZ,
    ZToA,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Selection {
    Auto,
    Mine(Arc<str>),
}

pub fn visible(library: &Library, search: &str, sort: Sort) -> Vec<Selection> {
    let mut favorites = library
        .templates
        .iter()
        .filter(|template| template.pinned)
        .collect::<Vec<_>>();
    favorites.sort_by(|a, b| {
        let order = |template: &Template| template.pin_order.unwrap_or(i64::MAX);
        order(a)
            .cmp(&order(b))
            .then_with(|| locale_cmp(&a.title, &b.title))
    });
    let mut others = library
        .templates
        .iter()
        .filter(|template| !template.pinned)
        .collect::<Vec<_>>();
    others.sort_by(|a, b| match sort {
        Sort::AToZ => locale_cmp(&a.title, &b.title),
        Sort::ZToA => locale_cmp(&b.title, &a.title),
    });
    let trimmed = search.trim().to_lowercase();
    let query = search.to_lowercase();
    let matches = |template: &Template| {
        trimmed.is_empty()
            || [&template.title, &template.description, &template.category]
                .iter()
                .any(|field| field.to_lowercase().contains(&query))
            || template
                .targets
                .iter()
                .any(|target| target.to_lowercase().contains(&query))
    };
    let auto = (trimmed.is_empty() || "auto".contains(&trimmed)).then_some(Selection::Auto);
    auto.into_iter()
        .chain(
            favorites
                .into_iter()
                .chain(others)
                .filter(|template| matches(template))
                .map(|template| Selection::Mine(template.id.clone())),
        )
        .collect()
}

pub fn resolve(library: &Library, selected: Option<&Selection>) -> Selection {
    match selected {
        Some(Selection::Auto) => Selection::Auto,
        Some(Selection::Mine(id)) if library.templates.iter().any(|t| &t.id == id) => {
            Selection::Mine(id.clone())
        }
        _ => library
            .templates
            .first()
            .map_or(Selection::Auto, |template| {
                Selection::Mine(template.id.clone())
            }),
    }
}

pub fn copy_title(title: &str) -> String {
    match title.trim() {
        "" => "Untitled (Copy)".into(),
        title if title.ends_with("(Copy)") => title.into(),
        title => format!("{title} (Copy)"),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Changes {
    pub title: Option<String>,
    pub description: Option<String>,
    pub icon: Option<Glyph>,
    pub targets: Option<Vec<Arc<str>>>,
    pub sections: Option<Vec<Section>>,
}

fn keeps_text(text: &str, stored: &str) -> bool {
    text.trim().is_empty() || text == stored
}

fn place_section<'a>(
    section: &'a Section,
    stored: &[Section],
    placed: &mut [Option<&'a Section>],
    tried: &mut [bool],
) -> bool {
    for (index, candidate) in stored.iter().enumerate() {
        if tried[index]
            || !keeps_text(&section.title, &candidate.title)
            || !keeps_text(&section.description, &candidate.description)
        {
            continue;
        }
        tried[index] = true;
        if placed[index].is_none_or(|other| place_section(other, stored, placed, tried)) {
            placed[index] = Some(section);
            return true;
        }
    }
    false
}

fn sections_add_text(sections: &[Section], stored: &[Section]) -> bool {
    let mut placed = vec![None; stored.len()];
    sections.iter().any(|section| {
        let blank = section.title.trim().is_empty() && section.description.trim().is_empty();
        !blank && !place_section(section, stored, &mut placed, &mut vec![false; stored.len()])
    })
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn merge(&mut self, newer: Self) {
        self.title = newer.title.or(self.title.take());
        self.description = newer.description.or(self.description.take());
        self.icon = newer.icon.or(self.icon.take());
        self.targets = newer.targets.or(self.targets.take());
        self.sections = newer.sections.or(self.sections.take());
    }

    pub fn adds_text(&self, stored: Option<&Template>) -> bool {
        let title = stored.map_or("", |stored| &stored.title);
        let description = stored.map_or("", |stored| &stored.description);
        let targets = stored.map_or(&[][..], |stored| &stored.targets);
        let sections = stored.map_or(&[][..], |stored| &stored.sections);
        let typed = |text: &Option<String>, stored: &str| {
            text.as_deref()
                .is_some_and(|text| !keeps_text(text, stored))
        };
        typed(&self.title, title)
            || typed(&self.description, description)
            || self
                .targets
                .iter()
                .flatten()
                .any(|target| !targets.contains(target))
            || sections_add_text(self.sections.as_deref().unwrap_or_default(), sections)
    }

    fn columns(self) -> Vec<(&'static str, Value)> {
        let mut columns = Vec::new();
        if let Some(title) = self.title {
            columns.push(("title", json!(title)));
        }
        if let Some(description) = self.description {
            columns.push(("description", json!(description)));
        }
        if let Some(icon) = self.icon {
            columns.push(("icon_json", json!(icon.to_json())));
        }
        if let Some(targets) = self.targets {
            columns.push(("targets_json", json!(json!(targets).to_string())));
        }
        if let Some(sections) = self.sections {
            let sections = sections
                .iter()
                .map(|section| json!({"title": section.title, "description": section.description}))
                .collect::<Vec<_>>();
            columns.push(("sections_json", json!(json!(sections).to_string())));
        }
        columns
    }
}

pub fn save(runtime: &RuntimeHandle, id: Arc<str>, changes: Changes) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let columns = changes.columns();
        if columns.is_empty() {
            return Ok(());
        }
        let assignments = columns
            .iter()
            .map(|(column, _)| format!("{column}=?"))
            .collect::<Vec<_>>()
            .join(",");
        let mut params = columns
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>();
        params.push(json!(id));
        transaction(
            &services.executor,
            vec![statement(
                format!("UPDATE templates SET {assignments},updated_at={NOW} WHERE id=?"),
                params,
                Some(1),
            )],
        )
        .await
    })
}

pub fn create(runtime: &RuntimeHandle, title: &'static str) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let id: Arc<str> = Uuid::new_v4().to_string().into();
        transaction(
            &services.executor,
            vec![statement(
                format!(
                    "INSERT INTO templates (id,title,description,pinned,icon_json,targets_json,sections_json,created_at,updated_at)
                    VALUES (?,?,'',0,?,NULL,'[]',{NOW},{NOW})"
                ),
                vec![
                    json!(id),
                    json!(title),
                    json!(Glyph::template_default().to_json()),
                ],
                Some(1),
            )],
        )
        .await?;
        Ok(id)
    })
}

pub fn duplicate(runtime: &RuntimeHandle, source: Arc<str>) -> Result<Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let rows = services
            .executor
            .execute("SELECT title FROM templates WHERE id=?".into(), vec![json!(source)])
            .await
            .map_err(failure)?;
        let title = rows
            .first()
            .and_then(|row| row["title"].as_str())
            .ok_or(desktop_runtime::ServiceError::Conflict)?;
        let id: Arc<str> = Uuid::new_v4().to_string().into();
        transaction(
            &services.executor,
            vec![statement(
                format!(
                    "INSERT INTO templates (id,title,description,pinned,pin_order,category,icon_json,targets_json,sections_json,created_at,updated_at)
                    SELECT ?,?,description,0,NULL,category,icon_json,targets_json,sections_json,{NOW},{NOW}
                    FROM templates WHERE id=?"
                ),
                vec![json!(id), json!(copy_title(title)), json!(source)],
                Some(1),
            )],
        )
        .await?;
        Ok(id)
    })
}

pub fn delete(runtime: &RuntimeHandle, id: Arc<str>) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let rows = services
            .executor
            .execute(
                "SELECT value_json FROM app_settings WHERE id=?".into(),
                vec![json!(super::calendar_rules::TEMPLATES_ID)],
            )
            .await
            .map_err(failure)?;
        let stored = rows.first().and_then(|row| row["value_json"].as_str());
        let mut statements = vec![
            statement(
                "DELETE FROM templates WHERE id=?".into(),
                vec![json!(id)],
                Some(1),
            ),
            statement(
                "UPDATE app_settings SET value_json='\"\"',updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id='selected_template_id' AND value_json=?".into(),
                vec![json!(json!(id).to_string())],
                None,
            ),
        ];
        if let Some(next) = super::calendar_rules::template_deleted(stored, &id) {
            statements.push(statement(
                "UPDATE app_settings SET value_json=?,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=? AND value_json=?".into(),
                vec![
                    json!(next),
                    json!(super::calendar_rules::TEMPLATES_ID),
                    json!(stored),
                ],
                Some(1),
            ));
        }
        transaction(&services.executor, statements).await
    })
}

pub fn toggle_favorite(runtime: &RuntimeHandle, id: Arc<str>) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        transaction(
            &services.executor,
            vec![statement(
                "UPDATE templates SET pinned=NOT pinned, pin_order=CASE WHEN pinned THEN 0
                    ELSE COALESCE((SELECT MAX(pin_order) FROM templates WHERE id<>?1),0)+1 END
                    WHERE id=?1"
                    .into(),
                vec![json!(id)],
                Some(1),
            )],
        )
        .await
    })
}

pub fn set_default(runtime: &RuntimeHandle, id: Arc<str>) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        transaction(
            &services.executor,
            vec![statement(
                "INSERT INTO app_settings (id,value_json,updated_at) VALUES ('selected_template_id',?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))
                    ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at"
                    .into(),
                vec![json!(json!(id).to_string())],
                Some(1),
            )],
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_format_saves_the_default_as_empty_and_refuses_blank() {
        let default = "## Summary\n- {{ language }}\n";
        assert_eq!(
            stored_format("## Summary\r\n- {{ language }}  ", default),
            Ok(String::new())
        );
        assert_eq!(stored_format("## Notes", default), Ok("## Notes".into()));
        assert!(stored_format("  \n", default).is_err());
        assert!(stored_format("{{ unknown_variable }}", default).is_err());
        assert_eq!(auto_format("", default), default);
        assert_eq!(auto_format("## Notes\n", default), "## Notes");
        let legacy = "# General Instructions\nx\n# About Notes\ny\n# Format Requirements\n## Notes\n# Custom Summary Instructions\nBe brief.";
        assert_eq!(auto_format(legacy, default), "## Notes\n\nBe brief.");
    }

    #[test]
    fn a_section_change_adds_text_only_when_a_section_gains_words() {
        let sections = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(title, description)| Section {
                    title: (*title).into(),
                    description: (*description).into(),
                })
                .collect::<Vec<_>>()
        };
        let stored = sections(&[("Decisions", "What was agreed"), ("Actions", "Who does it")]);
        for (changed, adds_text) in [
            (
                &[("Actions", "What was agreed"), ("Actions", "Who does it")][..],
                true,
            ),
            (
                &[("Decisions", "Who does it"), ("Actions", "Who does it")],
                true,
            ),
            (&[("Actions", "What was agreed")], true),
            (
                &[("Actions", "What was agreed"), ("Decisions", "Who does it")],
                true,
            ),
            (
                &[
                    ("Decisions", "What was agreed"),
                    ("Actions", "Who does it"),
                    ("Actions", ""),
                ],
                true,
            ),
            (
                &[("Actions", "Who does it"), ("Decisions", "What was agreed")],
                false,
            ),
            (&[("Actions", "Who does it")], false),
            (&[], false),
            (&[("", "What was agreed"), ("Actions", " ")], false),
            (
                &[
                    ("", ""),
                    ("Decisions", "What was agreed"),
                    ("Actions", "Who does it"),
                ],
                false,
            ),
        ] {
            assert_eq!(
                sections_add_text(&sections(changed), &stored),
                adds_text,
                "{changed:?}"
            );
        }

        let repeated = sections(&[("Actions", "Who does it"), ("Actions", "When it is due")]);
        for (changed, adds_text) in [
            (&[("", "Who does it"), ("Actions", "")][..], false),
            (&[("Actions", ""), ("", "Who does it")], false),
            (
                &[("Actions", ""), ("", "Who does it"), ("Actions", "")],
                true,
            ),
            (
                &[("Actions", ""), ("Actions", ""), ("", "Who does it")],
                true,
            ),
        ] {
            assert_eq!(
                sections_add_text(&sections(changed), &repeated),
                adds_text,
                "{changed:?}"
            );
        }
    }

    #[test]
    fn malformed_persisted_rows_keep_original_bytes_and_warning() {
        let template = StoredTemplate::decode("{broken".into(), "[false, \" Engineer \"]".into());
        assert!(template.sections.is_empty());
        assert!(!template.warnings.is_empty());
        assert_eq!(template.raw_sections.as_ref(), "{broken");
        assert_eq!(template.raw_targets.as_ref(), "[false, \" Engineer \"]");
        assert_eq!(template.targets, vec![Arc::<str>::from("Engineer")]);
    }

    #[test]
    fn legacy_strings_nested_json_and_blank_drafts_are_visible() {
        let raw =
            serde_json::to_string(r#"[" Legacy ",{"title":"","description":"draft"}]"#).unwrap();
        let template = StoredTemplate::decode(raw.into(), r#""Team""#.into());
        assert!(template.warnings.is_empty());
        assert_eq!(template.sections.len(), 2);
        assert_eq!(template.sections[0].title.as_ref(), "Legacy");
        assert_eq!(template.sections[1].description.as_ref(), "draft");
        assert_eq!(template.targets[0].as_ref(), "Team");
    }

    fn template(id: &str, title: &str, pinned: Option<i64>) -> Value {
        json!({"kind": "template", "id": id, "title": title, "description": "",
            "pinned": i64::from(pinned.is_some()), "pin_order": pinned,
            "sections_json": "[]", "targets_json": null, "icon_json": ""})
    }

    #[test]
    fn sidebar_lists_auto_then_favorites_then_titles_and_selects_the_first_by_id() {
        let library = decode_library(&[
            template("a", "zeta", None),
            template("b", "Alpha", None),
            template("c", "Mid", Some(2)),
            template("d", "Beta", Some(1)),
            json!({"kind": "setting", "id": "selected_template_id", "title": "\"b\""}),
            json!({"kind": "setting", "id": "auto_summary_prompt", "title": "\" \""}),
        ]);
        let ids = |list: Vec<Selection>| {
            list.into_iter()
                .map(|item| match item {
                    Selection::Auto => "auto".to_owned(),
                    Selection::Mine(id) => id.to_string(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(visible(&library, "", Sort::AToZ)),
            ["auto", "d", "c", "b", "a"]
        );
        assert_eq!(
            ids(visible(&library, "", Sort::ZToA)),
            ["auto", "d", "c", "a", "b"]
        );
        assert_eq!(ids(visible(&library, "ALP", Sort::AToZ)), ["b"]);
        assert_eq!(ids(visible(&library, "au", Sort::AToZ)), ["auto"]);
        assert_eq!(library.default_id.as_ref(), "b");
        assert!(!library.auto_customized);
        assert_eq!(resolve(&library, None), Selection::Mine("a".into()));
        assert_eq!(
            resolve(&library, Some(&Selection::Mine("gone".into()))),
            Selection::Mine("a".into())
        );
        assert_eq!(resolve(&Library::default(), None), Selection::Auto);
    }

    #[test]
    fn copies_are_titled_once() {
        assert_eq!(copy_title(" Sync "), "Sync (Copy)");
        assert_eq!(copy_title("Sync (Copy)"), "Sync (Copy)");
        assert_eq!(copy_title(""), "Untitled (Copy)");
    }
}
