//! Deterministic case retrieval over an already authorized snapshot.
//!
//! The host supplies a domain-neutral [`CaseTaxonomy`]: the entities a case
//! can be observed on (with an optional parent and peer group), the symptoms,
//! the conditions and the checks, each with aliases. Recall never depends on
//! a particular domain vocabulary.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::retrieval::normalize_match_text;
use crate::scope::MemoryScope;

/// Tag prefix naming the registered entity a record was observed on.
pub const ENTITY_TAG_PREFIX: &str = "xl:entity:";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CaseTaxonomy {
    pub current_entity: String,
    pub entities: Vec<Entity>,
    pub symptoms: Vec<Symptom>,
    #[serde(default)]
    pub conditions: Vec<Term>,
    #[serde(default)]
    pub checks: Vec<Term>,
}

/// A registered entity. `parent` is the broader class the entity belongs to;
/// `peer_group` groups entities that are interchangeable for recall.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    pub id: String,
    #[serde(default)]
    aliases: Vec<String>,
    parent: Option<String>,
    peer_group: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Symptom {
    pub id: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    generic_aliases: Vec<String>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Term {
    pub id: String,
    #[serde(default)]
    aliases: Vec<String>,
}

pub fn valid_case_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    id.len() <= 48
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

impl CaseTaxonomy {
    pub fn is_valid(&self) -> bool {
        self.current().is_some()
            && unique_ids(self.entities.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.symptoms.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.conditions.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.checks.iter().map(|entry| entry.id.as_str()))
            && self.entities.iter().all(|entity| {
                valid_aliases(&entity.aliases)
                    && entity.parent.as_deref().is_none_or(valid_case_id)
                    && entity.peer_group.as_deref().is_none_or(valid_case_id)
            })
            && self
                .symptoms
                .iter()
                .all(|entry| valid_aliases(&entry.aliases) && valid_aliases(&entry.generic_aliases))
            && self
                .conditions
                .iter()
                .chain(&self.checks)
                .all(|entry| valid_aliases(&entry.aliases))
    }

    fn current(&self) -> Option<&Entity> {
        self.entities
            .iter()
            .find(|entity| entity.id == self.current_entity)
    }
}

fn unique_ids<'a>(ids: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    let count_ok = ids.take(129).all(|id| valid_case_id(id) && seen.insert(id));
    count_ok && seen.len() <= 128
}

fn valid_aliases(aliases: &[String]) -> bool {
    aliases.len() <= 16
        && aliases.iter().all(|alias| {
            alias.len() <= 160
                && alias.chars().any(char::is_alphanumeric)
                && !alias.chars().any(char::is_control)
        })
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EntityMatch {
    Unconfirmed,
    SameParent,
    SamePeerGroup,
    SameEntity,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymptomMatch {
    LiteralOnly,
    GenericSameEntity,
    Specific,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    SourceRecord,
    Incomplete,
}

/// Derived projection. Only registry identifiers and canonical source keys
/// can reach the host; arbitrary historical text is used as matching input.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CaseHit {
    pub scope: MemoryScope,
    pub record_id: String,
    pub revision: u64,
    pub content_sha256: String,
    pub observed_entity: Option<String>,
    pub symptom: Option<String>,
    pub conditions: Vec<String>,
    pub checks: Vec<String>,
    pub matching_condition_count: usize,
    pub entity_match: EntityMatch,
    pub symptom_match: SymptomMatch,
    pub evidence: EvidenceStatus,
    pub current_entity_verification: &'static str,
}

impl CaseHit {
    pub(crate) fn compare_priority(&self, other: &Self) -> std::cmp::Ordering {
        other
            .relevance()
            .cmp(&self.relevance())
            .then_with(|| self.record_id.cmp(&other.record_id))
            .then_with(|| self.revision.cmp(&other.revision))
    }

    fn relevance(&self) -> (bool, usize, SymptomMatch, EntityMatch, usize) {
        (
            self.entity_match != EntityMatch::Unconfirmed
                && self.symptom_match != SymptomMatch::LiteralOnly,
            self.matching_condition_count,
            self.symptom_match,
            self.entity_match,
            self.checks.len(),
        )
    }
}

#[derive(Debug)]
pub(crate) struct CaseRow {
    pub scope: MemoryScope,
    pub record_id: String,
    pub revision: u64,
    pub content_sha256: String,
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
}

pub(crate) struct CaseMatcher<'a> {
    taxonomy: Option<&'a CaseTaxonomy>,
    symptom: Option<&'a Symptom>,
    literal: String,
    conditions: BTreeSet<&'a str>,
    automatic: bool,
}

impl<'a> CaseMatcher<'a> {
    pub(crate) fn new(
        taxonomy: Option<&'a CaseTaxonomy>,
        symptom: &str,
        conditions: &[String],
        automatic: bool,
    ) -> Self {
        let literal = normalize_match_text(symptom);
        let symptom = taxonomy.and_then(|taxonomy| {
            unique_match(
                taxonomy
                    .symptoms
                    .iter()
                    .filter(|entry| contains_term(&literal, &entry.id, &entry.aliases)),
            )
        });
        let conditions = taxonomy
            .into_iter()
            .flat_map(|taxonomy| &taxonomy.conditions)
            .filter(|entry| {
                conditions.iter().any(|condition| {
                    contains_term(&normalize_match_text(condition), &entry.id, &entry.aliases)
                })
            })
            .map(|entry| entry.id.as_str())
            .collect();
        Self {
            taxonomy,
            symptom,
            literal,
            conditions,
            automatic,
        }
    }

    pub(crate) fn eligible(&self) -> bool {
        !self.automatic || self.symptom.is_some()
    }

    pub(crate) fn classify(&self, row: CaseRow) -> Option<CaseHit> {
        let text = normalize_match_text(&format!("{}\n{}", row.title, row.content));
        let entity = self
            .taxonomy
            .and_then(|taxonomy| observed_entity(taxonomy, &row.tags, &text));
        let entity_match = match (self.taxonomy.and_then(CaseTaxonomy::current), entity) {
            (Some(current), Some(observed)) if current.id == observed.id => EntityMatch::SameEntity,
            (Some(current), Some(observed))
                if current.peer_group.is_some() && current.peer_group == observed.peer_group =>
            {
                EntityMatch::SamePeerGroup
            }
            (Some(current), Some(observed))
                if current.parent.is_some() && current.parent == observed.parent =>
            {
                EntityMatch::SameParent
            }
            _ => EntityMatch::Unconfirmed,
        };
        let symptom_tags: Vec<_> = tag_values(&row.tags, "xl:symptom:").collect();
        let symptom = match self.symptom {
            Some(want)
                if symptom_tags.as_slice() == [want.id.as_str()]
                    || (symptom_tags.is_empty()
                        && contains_term(&text, &want.id, &want.aliases)) =>
            {
                SymptomMatch::Specific
            }
            Some(want)
                if symptom_tags.is_empty()
                    && entity_match == EntityMatch::SameEntity
                    && want
                        .generic_aliases
                        .iter()
                        .any(|alias| contains_phrase(&text, alias)) =>
            {
                SymptomMatch::GenericSameEntity
            }
            _ => SymptomMatch::LiteralOnly,
        };
        let comparable =
            entity_match != EntityMatch::Unconfirmed && symptom != SymptomMatch::LiteralOnly;
        if !comparable
            && (self.automatic
                || (!contains_phrase(&text, &self.literal) && symptom == SymptomMatch::LiteralOnly))
        {
            return None;
        }

        let conditions = collect_terms(
            self.taxonomy.map(|taxonomy| taxonomy.conditions.as_slice()),
            &row.tags,
            "xl:condition:",
            &text,
        );
        let checks = collect_terms(
            self.taxonomy.map(|taxonomy| taxonomy.checks.as_slice()),
            &row.tags,
            "xl:check:",
            &text,
        );
        let condition_matches = conditions
            .iter()
            .filter(|id| self.conditions.contains(id.as_str()))
            .count();
        let evidence = if entity.is_some() && !checks.is_empty() {
            EvidenceStatus::SourceRecord
        } else {
            EvidenceStatus::Incomplete
        };
        Some(CaseHit {
            scope: row.scope,
            record_id: row.record_id,
            revision: row.revision,
            content_sha256: row.content_sha256,
            observed_entity: entity.map(|entity| entity.id.clone()),
            symptom: self
                .symptom
                .filter(|_| symptom != SymptomMatch::LiteralOnly)
                .map(|entry| entry.id.clone()),
            conditions,
            checks,
            matching_condition_count: condition_matches,
            entity_match,
            symptom_match: symptom,
            evidence,
            current_entity_verification: "pending",
        })
    }
}

fn collect_terms(
    registry: Option<&[Term]>,
    tags: &[String],
    prefix: &str,
    text: &str,
) -> Vec<String> {
    let mut values: Vec<_> = registry
        .unwrap_or_default()
        .iter()
        .filter(|entry| {
            tag_values(tags, prefix).any(|id| id == entry.id)
                || contains_term(text, &entry.id, &entry.aliases)
        })
        .map(|entry| entry.id.clone())
        .collect();
    values.sort_unstable();
    // A host gets a bounded projection of the matched conditions and checks.
    values.truncate(16);
    values
}

fn observed_entity<'a>(
    taxonomy: &'a CaseTaxonomy,
    tags: &[String],
    text: &str,
) -> Option<&'a Entity> {
    let ids: Vec<_> = tag_values(tags, ENTITY_TAG_PREFIX).collect();
    match ids.as_slice() {
        [id] => taxonomy.entities.iter().find(|entry| entry.id == *id),
        [] => unique_match(
            taxonomy
                .entities
                .iter()
                .filter(|entity| contains_term(text, &entity.id, &entity.aliases)),
        ),
        _ => None,
    }
}

fn tag_values<'a>(tags: &'a [String], prefix: &'a str) -> impl Iterator<Item = &'a str> {
    tags.iter().filter_map(move |tag| tag.strip_prefix(prefix))
}

fn unique_match<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn contains_term(text: &str, id: &str, aliases: &[String]) -> bool {
    contains_phrase(text, id) || aliases.iter().any(|alias| contains_phrase(text, alias))
}

fn contains_phrase(text: &str, phrase: &str) -> bool {
    let phrase = normalize_match_text(phrase);
    if phrase.is_empty() {
        return false;
    }
    let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    text.match_indices(&phrase).any(|(start, _)| {
        let has_left_boundary = !phrase.starts_with(token) || !text[..start].ends_with(token);
        let has_right_boundary =
            !phrase.ends_with(token) || !text[start + phrase.len()..].starts_with(token);
        has_left_boundary && has_right_boundary
    })
}
