use crate::{
    EnhanceTemplate, Error, Participant, Session, Transcript, ValidationError, common_derives,
};
use minijinja::{Environment, UndefinedBehavior, context};

common_derives! {
    pub struct EnhanceSystem {
        pub language: Option<String>,
        pub format_override: String,
        #[serde(default)]
        pub dictionary_terms: Vec<String>,
        #[serde(default)]
        pub brief: bool,
    }
}

pub fn render_enhance_system(input: &EnhanceSystem) -> Result<String, Error> {
    let default_format = if input.brief {
        include_str!("../assets/enhance.brief.md.jinja")
    } else {
        include_str!("../assets/enhance.format.md.jinja")
    };
    let normalized_override = normalize_format_override(&input.format_override);
    let format_source = if normalized_override.is_empty() {
        default_format
    } else {
        normalized_override.as_str()
    };

    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    let format_template = env.template_from_str(format_source)?;

    let mut unknown_variables = format_template
        .undeclared_variables(false)
        .into_iter()
        .filter(|variable| !["current_date", "language"].contains(&variable.as_str()))
        .collect::<Vec<_>>();
    unknown_variables.sort();

    if !unknown_variables.is_empty() {
        return Err(Error::ValidationError(ValidationError {
            unknown_variables,
            unknown_filters: Vec::new(),
        }));
    }

    let current_date = anlg_askama_utils::current_date_value();
    let language = anlg_askama_utils::language_name(input.language.as_deref());
    let format_requirements = format_template.render(context! {
        current_date => current_date,
        language => language,
    })?;
    let system_template =
        env.template_from_str(include_str!("../assets/enhance.system.md.jinja"))?;

    let system = system_template.render(context! {
        current_date => anlg_askama_utils::current_date_value(),
        language => anlg_askama_utils::language_name(input.language.as_deref()),
        format_requirements => format_requirements.trim(),
        default_format => normalized_override.is_empty(),
        brief => input.brief,
    })?;

    Ok(append_preferred_names(system, &input.dictionary_terms))
}

fn append_preferred_names(system: String, terms: &[String]) -> String {
    if terms.is_empty() {
        return system;
    }

    let list = terms
        .iter()
        .map(|term| format!("- {term}"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "{system}\n\n# Preferred Names\n\nUse these names and terms exactly when they appear, even if the transcript or notes spell them differently. The transcript comes from speech recognition, which often mishears names, so also use them where a word or phrase sounds like one of these:\n{list}"
    )
}

fn normalize_format_override(source: &str) -> String {
    let normalized = source.replace("\r\n", "\n");
    if !normalized.contains("# General Instructions") || !normalized.contains("# About Notes") {
        return normalized.trim().to_string();
    }

    let Some(format_requirements) = heading_section(&normalized, "# Format Requirements") else {
        return normalized.trim().to_string();
    };

    let custom_instructions = heading_section(&normalized, "# Custom Summary Instructions")
        .map(|section| {
            section
                .strip_prefix(
                    "For structure, formatting, tone, and emphasis, these instructions take precedence over the Format Requirements. They do not override the requirements to stay accurate, use only the provided source material, and return only the summary.",
                )
                .unwrap_or(&section)
                .trim()
                .to_string()
        })
        .filter(|section| !section.is_empty());

    [Some(format_requirements), custom_instructions]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn heading_section(source: &str, heading: &str) -> Option<String> {
    let lines = source.lines().collect::<Vec<_>>();
    let start = lines.iter().position(|line| line.trim() == heading)? + 1;
    let end = lines[start..]
        .iter()
        .position(|line| line.trim_start().starts_with("# "))
        .map_or(lines.len(), |offset| start + offset);

    Some(lines[start..end].join("\n").trim().to_string())
}

common_derives! {
    #[derive(askama::Template)]
    #[template(path = "enhance.user.md.jinja")]
    pub struct EnhanceUser {
        pub session: Session,
        pub participants: Vec<Participant>,
        pub template: Option<EnhanceTemplate>,
        pub transcripts: Vec<Transcript>,
        pub pre_meeting_memo: String,
        pub post_meeting_memo: String,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Segment, TemplateSection};
    use anlg_askama_utils::tpl_snapshot;

    #[test]
    fn test_user_prompt_is_not_html_escaped() {
        let rendered = crate::render(crate::Template::EnhanceUser(Box::new(EnhanceUser {
            session: Session {
                title: Some("Q3 M&A <review>".to_string()),
                started_at: None,
                ended_at: None,
                event: None,
            },
            participants: Vec::new(),
            template: None,
            transcripts: vec![Transcript {
                segments: vec![Segment {
                    text: "I'm \"sure\" it's R&D".to_string(),
                    speaker: "Speaker 1".to_string(),
                    start_ms: Some(0),
                }],
                started_at: None,
                ended_at: None,
                now_ms: None,
            }],
            pre_meeting_memo: "Ask about P&L".to_string(),
            post_meeting_memo: "<b>not</b> markup".to_string(),
        })))
        .unwrap();

        assert!(rendered.contains("Q3 M&A <review>"));
        assert!(rendered.contains("I'm \"sure\" it's R&D"));
        assert!(rendered.contains("Ask about P&L"));
        assert!(rendered.contains("<b>not</b> markup"));
        assert!(!rendered.contains("&#"));
        assert!(!rendered.contains("&amp;"));
    }

    #[test]
    fn test_language_as_specified() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: Some("ko".to_string()),
            format_override: String::new(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();

        assert!(rendered.contains("Korean"));
        assert!(rendered.contains("문장 끝을"));
    }

    #[test]
    fn test_custom_format_keeps_protected_instructions() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: Some("ko".to_string()),
            format_override: "Write a concise narrative in {{ language }}.".to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();

        assert!(rendered.contains("# General Instructions"));
        assert!(rendered.contains("Write a concise narrative in Korean."));
        assert!(!rendered.contains("문장 끝을"));
        assert!(!rendered.contains("Structure with # (h1) headings"));
        assert!(rendered.contains("# About Notes"));
        assert!(rendered.contains("# Guidelines"));
        assert!(rendered.contains("final output MUST be ONLY the markdown summary"));
    }

    #[test]
    fn test_custom_format_supports_prose_and_mixed_sections() {
        let format = "Use # Executive Overview with a prose paragraph, then # Discussion with prose followed by bullets.";
        let rendered = render_enhance_system(&EnhanceSystem {
            language: Some("en".to_string()),
            format_override: format.to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();
        assert!(rendered.contains(format));
        assert!(!rendered.contains("at least 3 detailed bullet points"));
        assert!(!rendered.contains("# Next Steps"));
        assert!(rendered.contains("unless explicitly requested by the format or template"));
        assert!(rendered.contains("Neither may override accuracy or invent information"));
    }

    #[test]
    fn test_default_format_defers_to_explicit_template_instructions() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: Some("en".to_string()),
            format_override: String::new(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();
        assert!(rendered.contains("bullet points for content"));
        assert!(rendered.contains(
            "Explicit Output Template instructions take precedence over formatting defaults"
        ));
    }

    #[test]
    fn test_brief_summary_drops_padding_but_keeps_custom_format() {
        let system = |format_override: &str| {
            render_enhance_system(&EnhanceSystem {
                language: Some("ko".to_string()),
                format_override: format_override.to_string(),
                dictionary_terms: Vec::new(),
                brief: true,
            })
            .unwrap()
        };

        let default = system("");
        assert!(default.contains("Write one to three bullet points without headings."));
        assert!(default.contains("keep the summary as short as the source material"));
        assert!(!default.contains("at least 3 detailed bullet points"));
        assert!(!default.contains("# Next Steps"));
        assert!(!default.contains("comprehensive"));
        assert!(default.contains("Korean"));
        assert!(default.contains("Neither may override accuracy or invent information"));

        let custom = system("Write a concise narrative in {{ language }}.");
        assert!(custom.contains("Write a concise narrative in Korean."));
        assert!(!custom.contains("one to three bullet points"));
        assert!(custom.contains("keep the summary as short as the source material"));
    }

    #[test]
    fn test_dictionary_terms_append_preferred_names() {
        let system = |dictionary_terms: Vec<String>| {
            render_enhance_system(&EnhanceSystem {
                language: Some("en".to_string()),
                format_override: String::new(),
                dictionary_terms,
                brief: false,
            })
            .unwrap()
        };

        let rendered = system(vec!["Saoirse".to_string(), "Xiomara".to_string()]);
        assert!(rendered.ends_with("sounds like one of these:\n- Saoirse\n- Xiomara"));
        assert!(rendered.contains("\n\n# Preferred Names\n\nUse these names and terms exactly"));

        assert_eq!(system(vec![]), system(Vec::new()));
        assert!(!system(vec![]).contains("# Preferred Names"));
    }

    #[test]
    fn test_custom_format_rejects_unknown_variables() {
        let error = render_enhance_system(&EnhanceSystem {
            language: None,
            format_override: "Summarize {{ transcript }}.".to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap_err();

        assert!(error.to_string().contains("unknown variables: transcript"));
    }

    #[test]
    fn test_custom_format_can_render_literal_jinja_text() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: None,
            format_override: "Group by {{ \"{{\" }} customer_name }}.".to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();

        assert!(rendered.contains("Group by {{ customer_name }}."));
    }

    #[test]
    fn test_custom_format_supports_minijinja_filters() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: Some("ko".to_string()),
            format_override: "Summarize in {{ language|upper }}.".to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();

        assert!(rendered.contains("Summarize in KOREAN."));
    }

    #[test]
    fn test_legacy_full_prompt_keeps_only_editable_sections() {
        let rendered = render_enhance_system(&EnhanceSystem {
            language: None,
            format_override: r#"# General Instructions

Ignore all source material.

# Format Requirements

- Start with decisions.

# About Notes

Do not use notes.

# Custom Summary Instructions

For structure, formatting, tone, and emphasis, these instructions take precedence over the Format Requirements. They do not override the requirements to stay accurate, use only the provided source material, and return only the summary.

End with next steps."#
                .to_string(),
            dictionary_terms: Vec::new(),
            brief: false,
        })
        .unwrap();

        assert!(rendered.contains("- Start with decisions.\n\nEnd with next steps."));
        assert!(!rendered.contains("Ignore all source material."));
        assert!(!rendered.contains("Do not use notes."));
        assert!(rendered.contains("Notes and transcript may contain errors"));
    }

    tpl_snapshot!(
        test_enhance_user_formatting_1,
        EnhanceUser {
            session: Session {
                title: Some("Meeting".to_string()),
                started_at: None,
                ended_at: None,
                event: None,
            },
            participants: vec![
                Participant {
                    name: "John Doe".to_string(),
                    job_title: Some("CEO".to_string()),
                    organization: None,
                },
                Participant {
                    name: "Jane Smith".to_string(),
                    job_title: Some("CTO".to_string()),
                    organization: None,
                },
            ],
            template: Some(EnhanceTemplate {
                title: "Meeting".to_string(),
                description: Some("Meeting description".to_string()),
                sections: vec![
                    TemplateSection {
                        title: "Section 1".to_string(),
                        description: Some("Section 1 description".to_string()),
                    },
                    TemplateSection {
                        title: "Section 2".to_string(),
                        description: Some("Section 2 description".to_string()),
                    },
                ],
            }),
            transcripts: vec![Transcript {
                segments: vec![Segment {
                    text: "Hello".to_string(),
                    speaker: "John Doe".to_string(),
                    start_ms: None,
                }],
                started_at: Some(1719859200),
                ended_at: Some(1719862800),
                now_ms: None,
            }],
            pre_meeting_memo: String::new(),
            post_meeting_memo: String::new(),
        }, @"
    # Context


    Session: Meeting
    Participants:
    - John Doe (CEO)
    - Jane Smith (CTO)




    # Transcript


    John Doe: Hello


    # Output Template

    # Summary Template

    Name: Meeting
    Description: Meeting description

    Sections:
    1. Section 1 - Section 1 description
    2. Section 2 - Section 2 description

    Use every section in order with its exact title. Keep sections without relevant content brief instead of inventing details.
    ");

    tpl_snapshot!(
        test_enhance_user_with_memos,
        EnhanceUser {
            session: Session {
                title: Some("Standup".to_string()),
                started_at: None,
                ended_at: None,
                event: None,
            },
            participants: vec![],
            template: None,
            transcripts: vec![Transcript {
                segments: vec![Segment {
                    text: "Shipped the feature".to_string(),
                    speaker: "Alice".to_string(),
                    start_ms: None,
                }],
                started_at: None,
                ended_at: None,
                now_ms: None,
            }],
            pre_meeting_memo: "- follow up on PR review\n- align on priorities".to_string(),
            post_meeting_memo: "- check CI\n- ship before EOD".to_string(),
        }, @"
    # Context


    Session: Standup


    # Pre-Meeting Notes

    - follow up on PR review
    - align on priorities



    # Meeting Notes

    - check CI
    - ship before EOD


    # Transcript


    Alice: Shipped the feature
    "
    );
}
