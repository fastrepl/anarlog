use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CrmContactQuery {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmContact {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub company_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linkedin_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmDeal {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmNote {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmContactContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<CrmContact>,
    pub deals: Vec<CrmDeal>,
    pub notes: Vec<CrmNote>,
}

#[derive(Debug, Clone)]
pub struct CrmNoteInput {
    pub contact_id: Option<String>,
    pub query: CrmContactQuery,
    pub title: String,
    pub body: String,
    pub occurred_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CrmLoggedNote {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note_id: Option<String>,
    pub contact_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A raw contact matches when the email is exactly the requested one, or —
/// with no email to check — the normalized name contains the query.
pub fn contact_matches(contact: &CrmContact, query: &CrmContactQuery) -> bool {
    let query_email = query
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_ascii_lowercase);
    let query_name = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(email) = &query_email {
        return contact
            .email
            .as_deref()
            .map(str::to_ascii_lowercase)
            .is_some_and(|candidate| candidate == *email);
    }
    if let Some(name) = &query_name {
        return contact
            .name
            .as_deref()
            .map(str::to_ascii_lowercase)
            .is_some_and(|candidate| candidate.contains(name));
    }
    false
}

pub fn matching_contacts(
    contacts: Vec<CrmContact>,
    query: &CrmContactQuery,
    limit: usize,
) -> Vec<CrmContact> {
    contacts
        .into_iter()
        .filter(|contact| contact_matches(contact, query))
        .take(limit)
        .collect()
}

pub(crate) fn normalize_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(crate) fn is_email_query(query: &CrmContactQuery) -> bool {
    query
        .email
        .as_deref()
        .map(str::trim)
        .is_some_and(|email| !email.is_empty())
}

pub(crate) fn normalized_name_query(query: &CrmContactQuery) -> Option<String> {
    query
        .name
        .as_deref()
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritebackMatchError {
    NotFound,
    Ambiguous(usize),
    UnverifiedUniqueness,
}

/// Incrementally collects exact normalized-name matches across paginated search responses for
/// name-only note writeback, deduplicating by non-empty contact ID and stopping early once
/// ambiguity (>= 2 matches) is established.
pub(crate) struct NameWritebackCollector<T> {
    target_name: String,
    seen_ids: std::collections::HashSet<String>,
    matches: Vec<T>,
}

impl<T> NameWritebackCollector<T> {
    pub(crate) fn new(query: &CrmContactQuery) -> Option<Self> {
        let target_name = query
            .name
            .as_deref()
            .map(normalize_name)
            .filter(|name| !name.is_empty())?;
        Some(Self {
            target_name,
            seen_ids: std::collections::HashSet::new(),
            matches: Vec::new(),
        })
    }

    pub(crate) fn push_page(&mut self, items: Vec<T>, contact_of: impl Fn(&T) -> &CrmContact) {
        for item in items {
            let contact = contact_of(&item);
            if contact
                .name
                .as_deref()
                .map(normalize_name)
                .is_some_and(|candidate| candidate == self.target_name)
            {
                if let Some(id) = contact.id.as_deref().filter(|id| !id.is_empty())
                    && !self.seen_ids.insert(id.to_owned())
                {
                    continue;
                }
                self.matches.push(item);
            }
        }
    }

    pub(crate) fn is_ambiguous(&self) -> bool {
        self.matches.len() >= 2
    }

    pub(crate) fn finish(self, has_more: bool) -> std::result::Result<T, WritebackMatchError> {
        match self.matches.len() {
            0 => Err(WritebackMatchError::NotFound),
            1 if has_more => Err(WritebackMatchError::UnverifiedUniqueness),
            1 => Ok(self.matches.into_iter().next().unwrap()),
            count => Err(WritebackMatchError::Ambiguous(count)),
        }
    }
}

/// Resolves a single target contact for note writeback (`log_note`).
/// When `query.email` is present, matches exact email (case-insensitively).
/// When `query.email` is absent, requires a unique exact normalized full-name
/// match so substring hits (e.g. "Ann Lee" vs "Joann Lee") or ambiguous names
/// never attach meeting notes to the wrong CRM contact.
pub fn resolve_writeback_contact<T>(
    candidates: Vec<T>,
    query: &CrmContactQuery,
    contact_of: impl Fn(&T) -> &CrmContact,
) -> std::result::Result<T, WritebackMatchError> {
    let query_email = query
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_ascii_lowercase);
    if let Some(email) = query_email {
        return candidates
            .into_iter()
            .find(|item| {
                contact_of(item)
                    .email
                    .as_deref()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .is_some_and(|candidate| candidate == email)
            })
            .ok_or(WritebackMatchError::NotFound);
    }

    let query_name = query
        .name
        .as_deref()
        .map(normalize_name)
        .filter(|name| !name.is_empty());
    let Some(name) = query_name else {
        return Err(WritebackMatchError::NotFound);
    };

    let mut seen_ids = std::collections::HashSet::new();
    let mut exact_matches = Vec::new();
    for item in candidates {
        let contact = contact_of(&item);
        if contact
            .name
            .as_deref()
            .map(normalize_name)
            .is_some_and(|candidate| candidate == name)
        {
            if let Some(id) = contact.id.as_deref().filter(|id| !id.is_empty())
                && !seen_ids.insert(id.to_owned())
            {
                continue;
            }
            exact_matches.push(item);
        }
    }

    match exact_matches.len() {
        0 => Err(WritebackMatchError::NotFound),
        1 => Ok(exact_matches.into_iter().next().unwrap()),
        count => Err(WritebackMatchError::Ambiguous(count)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(email: Option<&str>, name: Option<&str>) -> CrmContact {
        CrmContact {
            id: None,
            name: name.map(str::to_string),
            email: email.map(str::to_string),
            company_name: None,
            job_title: None,
            phone: None,
            linkedin_url: None,
            url: None,
        }
    }

    fn contact_with_id(id: &str, email: Option<&str>, name: Option<&str>) -> CrmContact {
        CrmContact {
            id: Some(id.to_string()),
            ..contact(email, name)
        }
    }

    #[test]
    fn matches_exact_email_case_insensitively() {
        let query = CrmContactQuery {
            email: Some("ada@example.com".to_string()),
            name: None,
        };
        assert!(contact_matches(
            &contact(Some("Ada@Example.com"), None),
            &query
        ));
        assert!(!contact_matches(
            &contact(Some("other@example.com"), None),
            &query
        ));
    }

    #[test]
    fn falls_back_to_name_match() {
        let query = CrmContactQuery {
            email: None,
            name: Some("lovelace".to_string()),
        };
        assert!(contact_matches(
            &contact(None, Some("Ada Lovelace")),
            &query
        ));
        assert!(!contact_matches(
            &contact(None, Some("Alan Turing")),
            &query
        ));
    }

    #[test]
    fn writeback_name_only_rejects_substrings_and_ambiguous_matches() {
        let substring_query = CrmContactQuery {
            email: None,
            name: Some("Ann Lee".to_string()),
        };
        assert_eq!(
            resolve_writeback_contact(
                vec![
                    contact_with_id("1", None, Some("Joann Lee")),
                    contact_with_id("2", None, Some("Ann Leeman")),
                ],
                &substring_query,
                |c| c,
            ),
            Err(WritebackMatchError::NotFound)
        );

        let exact_query = CrmContactQuery {
            email: None,
            name: Some("  ada   lovelace ".to_string()),
        };
        let unique = resolve_writeback_contact(
            vec![
                contact_with_id("1", None, Some("Ada Lovelace")),
                contact_with_id("2", None, Some("Ada Lovelace Jr")),
            ],
            &exact_query,
            |c| c,
        )
        .unwrap();
        assert_eq!(unique.id.as_deref(), Some("1"));

        let ambiguous = resolve_writeback_contact(
            vec![
                contact_with_id("1", Some("ada@one.com"), Some("Ada Lovelace")),
                contact_with_id("2", Some("ada@two.com"), Some("ada lovelace")),
            ],
            &exact_query,
            |c| c,
        );
        assert_eq!(ambiguous, Err(WritebackMatchError::Ambiguous(2)));

        // Duplicate search hits for the same contact ID do not trigger ambiguity.
        let deduped = resolve_writeback_contact(
            vec![
                contact_with_id("1", None, Some("Ada Lovelace")),
                contact_with_id("1", None, Some("Ada Lovelace")),
            ],
            &exact_query,
            |c| c,
        )
        .unwrap();
        assert_eq!(deduped.id.as_deref(), Some("1"));
    }
}
