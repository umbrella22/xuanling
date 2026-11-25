//! Deterministic hardware retrieval over an already authorized snapshot.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::retrieval::normalize_match_text;
use crate::scope::MemoryScope;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HardwareCatalog {
    pub current_board: String,
    pub boards: Vec<Board>,
    pub symptoms: Vec<Symptom>,
    #[serde(default)]
    pub conditions: Vec<Term>,
    #[serde(default)]
    pub checks: Vec<Term>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Board {
    pub id: String,
    #[serde(default)]
    aliases: Vec<String>,
    chip_family: Option<String>,
    similar_group: Option<String>,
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

impl HardwareCatalog {
    pub fn is_valid(&self) -> bool {
        self.current().is_some()
            && unique_ids(self.boards.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.symptoms.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.conditions.iter().map(|entry| entry.id.as_str()))
            && unique_ids(self.checks.iter().map(|entry| entry.id.as_str()))
            && self.boards.iter().all(|board| {
                valid_aliases(&board.aliases)
                    && board.chip_family.as_deref().is_none_or(valid_case_id)
                    && board.similar_group.as_deref().is_none_or(valid_case_id)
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

    fn current(&self) -> Option<&Board> {
        self.boards
            .iter()
            .find(|board| board.id == self.current_board)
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
pub enum HardwareMatch {
    Unconfirmed,
    SameChipFamily,
    SimilarBoard,
    SameBoard,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymptomMatch {
    LiteralOnly,
    GenericSameBoard,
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
    pub observed_board: Option<String>,
    pub symptom: Option<String>,
    pub conditions: Vec<String>,
    pub checks: Vec<String>,
    pub matching_condition_count: usize,
    pub hardware_match: HardwareMatch,
    pub symptom_match: SymptomMatch,
    pub evidence: EvidenceStatus,
    pub current_board_verification: &'static str,
}

impl CaseHit {
    pub(crate) fn compare_priority(&self, other: &Self) -> std::cmp::Ordering {
        other
            .relevance()
            .cmp(&self.relevance())
            .then_with(|| self.record_id.cmp(&other.record_id))
            .then_with(|| self.revision.cmp(&other.revision))
    }

    fn relevance(&self) -> (bool, usize, SymptomMatch, HardwareMatch, usize) {
        (
            self.hardware_match != HardwareMatch::Unconfirmed
                && self.symptom_match != SymptomMatch::LiteralOnly,
            self.matching_condition_count,
            self.symptom_match,
            self.hardware_match,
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
    catalog: Option<&'a HardwareCatalog>,
    symptom: Option<&'a Symptom>,
    literal: String,
    conditions: BTreeSet<&'a str>,
    automatic: bool,
}

impl<'a> CaseMatcher<'a> {
    pub(crate) fn new(
        catalog: Option<&'a HardwareCatalog>,
        symptom: &str,
        conditions: &[String],
        automatic: bool,
    ) -> Self {
        let literal = normalize_match_text(symptom);
        let symptom = catalog.and_then(|catalog| {
            unique_match(
                catalog
                    .symptoms
                    .iter()
                    .filter(|entry| contains_term(&literal, &entry.id, &entry.aliases)),
            )
        });
        let conditions = catalog
            .into_iter()
            .flat_map(|catalog| &catalog.conditions)
            .filter(|entry| {
                conditions.iter().any(|condition| {
                    contains_term(&normalize_match_text(condition), &entry.id, &entry.aliases)
                })
            })
            .map(|entry| entry.id.as_str())
            .collect();
        Self {
            catalog,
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
        let board = self
            .catalog
            .and_then(|catalog| observed_board(catalog, &row.tags, &text));
        let hardware = match (self.catalog.and_then(HardwareCatalog::current), board) {
            (Some(current), Some(observed)) if current.id == observed.id => {
                HardwareMatch::SameBoard
            }
            (Some(current), Some(observed))
                if current.similar_group.is_some()
                    && current.similar_group == observed.similar_group =>
            {
                HardwareMatch::SimilarBoard
            }
            (Some(current), Some(observed))
                if current.chip_family.is_some() && current.chip_family == observed.chip_family =>
            {
                HardwareMatch::SameChipFamily
            }
            _ => HardwareMatch::Unconfirmed,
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
                    && hardware == HardwareMatch::SameBoard
                    && want
                        .generic_aliases
                        .iter()
                        .any(|alias| contains_phrase(&text, alias)) =>
            {
                SymptomMatch::GenericSameBoard
            }
            _ => SymptomMatch::LiteralOnly,
        };
        let comparable =
            hardware != HardwareMatch::Unconfirmed && symptom != SymptomMatch::LiteralOnly;
        if !comparable
            && (self.automatic
                || (!contains_phrase(&text, &self.literal) && symptom == SymptomMatch::LiteralOnly))
        {
            return None;
        }

        let conditions = collect_terms(
            self.catalog.map(|catalog| catalog.conditions.as_slice()),
            &row.tags,
            "xl:condition:",
            &text,
        );
        let checks = collect_terms(
            self.catalog.map(|catalog| catalog.checks.as_slice()),
            &row.tags,
            "xl:check:",
            &text,
        );
        let condition_matches = conditions
            .iter()
            .filter(|id| self.conditions.contains(id.as_str()))
            .count();
        let evidence = if board.is_some() && !checks.is_empty() {
            EvidenceStatus::SourceRecord
        } else {
            EvidenceStatus::Incomplete
        };
        Some(CaseHit {
            scope: row.scope,
            record_id: row.record_id,
            revision: row.revision,
            content_sha256: row.content_sha256,
            observed_board: board.map(|board| board.id.clone()),
            symptom: self
                .symptom
                .filter(|_| symptom != SymptomMatch::LiteralOnly)
                .map(|entry| entry.id.clone()),
            conditions,
            checks,
            matching_condition_count: condition_matches,
            hardware_match: hardware,
            symptom_match: symptom,
            evidence,
            current_board_verification: "pending",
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

fn observed_board<'a>(
    catalog: &'a HardwareCatalog,
    tags: &[String],
    text: &str,
) -> Option<&'a Board> {
    let ids: Vec<_> = tag_values(tags, "xl:board:").collect();
    match ids.as_slice() {
        [id] => catalog.boards.iter().find(|entry| entry.id == *id),
        [] => unique_match(
            catalog
                .boards
                .iter()
                .filter(|board| contains_term(text, &board.id, &board.aliases)),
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
