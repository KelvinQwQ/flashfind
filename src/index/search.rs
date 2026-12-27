//! Query execution against the FTS5 candidate index.

use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::PathBuf;
use unicode_normalization::UnicodeNormalization;

use super::query::{parse_expression, Expr};
use super::{Index, Kind, PageCache, SearchPage, SearchResult, SortKey};

/// Upper bound on a paged result window. Matches the historical CLI ceiling so
/// `--offset` beyond it cannot silently walk a larger list.
const MAX_RESULT_WINDOW: usize = 10_001;

/// Fixed candidate window for expression queries. Keeping it independent of
/// the requested page size makes rankings deterministic: the first page and a
/// later page are slices of the same ordering instead of two different scans.
const MAX_CANDIDATE_WINDOW: usize = 40_000;

/// Raw candidate row: `(path, kind, size, modified, name_folded, name_folded)`.
type Candidate = (String, Kind, u64, Option<i64>, String, String);

/// A single query term, resolved into a candidate strategy and an exact matcher.
///
/// Candidate retrieval may over-approximate (FTS5 trigram, bounded `LIKE`, or a
/// length predicate); [`Term::matches`] is the authority on whether a row is a
/// real match, so the index never changes the meaning of a query.
struct Term {
    /// Case-folded pattern, including any glob metacharacters.
    pattern: String,
    /// Longest run without `*`/`?`; anchors candidate selection.
    literal: String,
    /// Compiled glob when the pattern contains `*` or `?`.
    glob: Option<Vec<char>>,
}

impl Term {
    fn new(raw: &str) -> Self {
        let pattern = fold(raw.trim());
        let glob = pattern
            .contains(['*', '?'])
            .then(|| pattern.chars().collect());
        let literal = longest_literal(&pattern);
        Self {
            pattern,
            literal,
            glob,
        }
    }

    fn is_empty(&self) -> bool {
        self.pattern.is_empty()
    }

    /// Exact match against a case-folded name, returning its quality score
    /// (higher is better) or `None` when it does not match.
    fn match_score(&self, name_folded: &str) -> Option<u8> {
        match &self.glob {
            Some(pattern) => glob_matches_compiled(pattern, name_folded).then(|| {
                if name_folded == self.pattern {
                    2
                } else {
                    1
                }
            }),
            None => {
                if name_folded == self.pattern {
                    Some(3)
                } else if name_folded.starts_with(&self.pattern) {
                    Some(2)
                } else if name_folded.contains(&self.pattern) {
                    Some(1)
                } else {
                    None
                }
            }
        }
    }

    /// Fetches at most `limit` raw candidates, before exact verification.
    fn candidates(&self, connection: &Connection, limit: i64) -> Result<Vec<Candidate>> {
        let mut candidates = Vec::new();
        if self.literal.chars().count() >= 3 {
            let mut statement = connection.prepare(
                "SELECT f.path, f.kind, f.size, f.modified, f.name_folded, f.name_folded
                 FROM file_grams g JOIN files f ON f.id = g.rowid
                 WHERE g.name_folded MATCH ?1
                 ORDER BY rank, f.rowid
                 LIMIT ?2",
            )?;
            let rows =
                statement.query_map(params![fts_phrase(&self.literal), limit], row_from_query)?;
            for row in rows {
                candidates.push(row?);
            }
        } else if !self.literal.is_empty() {
            // One/two-character text is deliberately supported. It cannot use a
            // trigram index, so SQLite stops as soon as it has a bounded
            // candidate set; the asynchronous TUI keeps this off the UI thread.
            let pattern = like_contains_pattern(&self.literal);
            let mut statement = connection.prepare(
                "SELECT path, kind, size, modified, name_folded, name_folded FROM files
                 WHERE name_folded LIKE ?1 ESCAPE '\\'
                 LIMIT ?2",
            )?;
            let rows = statement.query_map(params![pattern, limit], row_from_query)?;
            for row in rows {
                candidates.push(row?);
            }
        } else {
            // A pure wildcard is valid. Its minimum-length predicate is cheap,
            // returns immediately for `*`, and avoids an unbounded Rust scan.
            let (question_marks, has_star) =
                pure_glob_shape(&self.pattern).expect("pattern has no literal");
            let operator = if has_star { ">=" } else { "=" };
            let sql = format!(
                "SELECT path, kind, size, modified, name_folded, name_folded FROM files
                 WHERE length(name_folded) {operator} ?1
                 LIMIT ?2"
            );
            let mut statement = connection.prepare(&sql)?;
            let rows =
                statement.query_map(params![question_marks as i64, limit], row_from_query)?;
            for row in rows {
                candidates.push(row?);
            }
        }
        Ok(candidates)
    }
}

impl Index {
    /// Searches a case-insensitive Unicode glob term. `*` matches zero or more
    /// characters and `?` exactly one. A longest literal fragment drives FTS5;
    /// the glob itself is always verified in Rust, so FTS never changes meaning.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        Ok(self
            .search_scored(query, limit)?
            .into_iter()
            .map(|(result, _)| result)
            .collect())
    }

    /// Like [`Self::search`], but keeps the per-term quality score so compound
    /// expressions can rank exact and prefix matches ahead of inner substrings.
    fn search_scored(&self, query: &str, limit: usize) -> Result<Vec<(SearchResult, u8)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // The requested page size drives candidate collection. This keeps the
        // 200-row TUI first page cheap while allowing a CLI/user to page much
        // further than 200 without silently losing indexed matches.
        let candidate_limit = limit.saturating_mul(6).clamp(256, 50_000) as i64;
        self.search_scored_with_candidate_limit(query, limit, candidate_limit)
    }

    /// Scores candidates fetched with an explicit SQL window. Expression
    /// queries fix the candidate window independently of the requested page,
    /// so their pages are slices of one deterministic ranking.
    fn search_scored_with_candidate_limit(
        &self,
        query: &str,
        limit: usize,
        candidate_limit: i64,
    ) -> Result<Vec<(SearchResult, u8)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let term = Term::new(query);
        if term.is_empty() {
            return Ok(Vec::new());
        }
        let candidates = term.candidates(&self.connection, candidate_limit)?;
        let mut matches = candidates
            .into_iter()
            .filter_map(|candidate| {
                let score = term.match_score(&candidate.4)?;
                Some((candidate, score))
            })
            .collect::<Vec<_>>();
        if matches.len() > limit {
            matches.select_nth_unstable_by(limit, compare_scored);
            matches.truncate(limit);
        }
        matches.sort_by(compare_scored);
        Ok(matches
            .into_iter()
            .map(|(candidate, score)| (search_result(candidate), score))
            .collect())
    }

    /// Evaluates a parsed query expression, most relevant matches first.
    pub fn search_expression(&self, expression: &str, limit: usize) -> Result<Vec<SearchResult>> {
        self.search_expression_sorted(expression, limit, SortKey::Relevance)
    }

    /// Evaluates a parsed query expression and orders the result by `sort`.
    ///
    /// Every page is a slice of the same ranking over a fixed candidate window
    /// (`MAX_CANDIDATE_WINDOW` per term, capped at [`MAX_RESULT_WINDOW`] total
    /// results), so `--offset` paging and TUI "load more" never shift or
    /// duplicate rows.
    pub fn search_expression_sorted(
        &self,
        expression: &str,
        limit: usize,
        sort: SortKey,
    ) -> Result<Vec<SearchResult>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let take = limit.min(MAX_RESULT_WINDOW);
        let parsed = parse_expression(expression)?;
        if let Expr::Term(term) = &parsed {
            if sort == SortKey::Relevance {
                let candidate_limit =
                    MAX_CANDIDATE_WINDOW.saturating_mul(6).clamp(256, 50_000) as i64;
                return Ok(self
                    .search_scored_with_candidate_limit(term, take, candidate_limit)?
                    .into_iter()
                    .map(|(result, _)| result)
                    .collect());
            }
            let mut results = self
                .search_scored(term, MAX_CANDIDATE_WINDOW)?
                .into_iter()
                .map(|(result, score)| (result, u16::from(score)))
                .collect::<Vec<_>>();
            sort_results(&mut results, sort);
            return Ok(results
                .into_iter()
                .take(take)
                .map(|(result, _)| result)
                .collect());
        }
        let mut results = self
            .evaluate(&parsed, MAX_CANDIDATE_WINDOW)?
            .into_values()
            .collect::<Vec<_>>();
        sort_results(&mut results, sort);
        Ok(results
            .into_iter()
            .take(take)
            .map(|(result, _)| result)
            .collect())
    }

    /// Evaluates an expression tree into path-keyed results with a match score.
    ///
    /// A `Term` contributes its quality score; `And` intersects the path sets
    /// and sums the scores of the terms that matched; `Or` unions them and
    /// keeps the best score for each path.
    fn evaluate(
        &self,
        expression: &Expr,
        candidate_limit: usize,
    ) -> Result<HashMap<PathBuf, (SearchResult, u16)>> {
        Ok(match expression {
            Expr::Term(term) => self
                .search_scored(term, candidate_limit)?
                .into_iter()
                .map(|(result, score)| {
                    let path = result.path.clone();
                    (path, (result, u16::from(score)))
                })
                .collect(),
            Expr::And(children) => {
                let mut children = children.iter();
                let Some(first) = children.next() else {
                    return Ok(HashMap::new());
                };
                let mut intersection = self.evaluate(first, candidate_limit)?;
                for child in children {
                    if intersection.is_empty() {
                        break;
                    }
                    let current = self.evaluate(child, candidate_limit)?;
                    intersection = intersection
                        .into_iter()
                        .filter_map(|(path, (result, score))| {
                            current
                                .get(&path)
                                .map(|(_, next)| (path, (result, score.saturating_add(*next))))
                        })
                        .collect();
                }
                intersection
            }
            Expr::Or(children) => {
                let mut union = HashMap::new();
                for child in children {
                    for (path, value) in self.evaluate(child, candidate_limit)? {
                        union
                            .entry(path)
                            .and_modify(|existing: &mut (SearchResult, u16)| {
                                existing.1 = existing.1.max(value.1);
                            })
                            .or_insert(value);
                    }
                }
                union
            }
        })
    }

    /// Returns a stable slice of a ranked expression result.
    ///
    /// The full ranking is memoized per `(expression, data_version)`, so
    /// scrolling to deeper pages costs a slice instead of recomputing the
    /// prefix on every request. The cache is bounded by [`MAX_RESULT_WINDOW`].
    pub fn search_expression_page(
        &self,
        expression: &str,
        offset: usize,
        limit: usize,
        sort: SortKey,
    ) -> Result<SearchPage> {
        if limit == 0 {
            return Ok(SearchPage {
                results: Vec::new(),
                has_more: false,
            });
        }
        let requested = offset
            .saturating_add(limit)
            .saturating_add(1)
            .min(MAX_RESULT_WINDOW);
        let version = self.data_version()?;
        // Two states matter. A fresh expression computes only the requested
        // window, so the first page stays cheap. Once the caller pages past
        // that window, the whole allowed window is computed in one go so every
        // later page is a cheap slice rather than a fresh deepening scan.
        let (rebuild, already_partial) = {
            let cache = self.page_cache.borrow();
            match cache.as_ref() {
                Some(entry)
                    if entry.expression == expression
                        && entry.sort == sort
                        && entry.data_version == version =>
                {
                    let sufficient = entry.complete || entry.results.len() >= requested;
                    (!sufficient, true)
                }
                _ => (true, false),
            }
        };
        if rebuild {
            let target = if already_partial {
                MAX_RESULT_WINDOW
            } else {
                requested
            };
            let results = self.search_expression_sorted(expression, target, sort)?;
            let complete = results.len() < target;
            *self.page_cache.borrow_mut() = Some(PageCache {
                expression: expression.to_owned(),
                sort,
                data_version: version,
                results,
                complete,
            });
        }
        let cache = self.page_cache.borrow();
        let entry = cache.as_ref().expect("page cache just populated");
        let results = &entry.results;
        let has_more = results.len() > offset.saturating_add(limit);
        let start = offset.min(results.len());
        let end = start.saturating_add(limit).min(results.len());
        Ok(SearchPage {
            results: results[start..end].to_vec(),
            has_more,
        })
    }
}

fn compare_scored(left: &(Candidate, u8), right: &(Candidate, u8)) -> std::cmp::Ordering {
    right
        .1
        .cmp(&left.1)
        .then_with(|| left.0 .0.cmp(&right.0 .0))
}

fn search_result((path, kind, size, modified, _, _): Candidate) -> SearchResult {
    SearchResult {
        path: PathBuf::from(path),
        kind,
        size,
        modified,
    }
}

/// Orders ranked results. Every key falls back to the path so paging is stable.
fn sort_results(results: &mut [(SearchResult, u16)], sort: SortKey) {
    match sort {
        SortKey::Relevance => {
            results.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.path.cmp(&b.0.path)))
        }
        SortKey::Name => results.sort_by_cached_key(|(result, _)| {
            let name = result
                .path
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            (name, result.path.clone())
        }),
        SortKey::Size => results.sort_by(|a, b| {
            b.0.size
                .cmp(&a.0.size)
                .then_with(|| a.0.path.cmp(&b.0.path))
        }),
        SortKey::Modified => results.sort_by(|a, b| {
            b.0.modified
                .cmp(&a.0.modified)
                .then_with(|| a.0.path.cmp(&b.0.path))
        }),
    }
}

fn row_from_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<Candidate> {
    let kind: String = row.get(1)?;
    Ok((
        row.get(0)?,
        match kind.as_str() {
            "directory" => Kind::Directory,
            "symlink" => Kind::Symlink,
            "other" => Kind::Other,
            _ => Kind::File,
        },
        row.get::<_, i64>(2)? as u64,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

pub(super) fn longest_literal(pattern: &str) -> String {
    pattern
        .split(['*', '?'])
        .max_by_key(|fragment| fragment.chars().count())
        .unwrap_or_default()
        .to_owned()
}

/// Escapes an FTS5 phrase so punctuation in a filename is treated literally.
fn fts_phrase(literal: &str) -> String {
    format!("\"{}\"", literal.replace('"', "\"\""))
}

pub(super) fn like_contains_pattern(literal: &str) -> String {
    let escaped = literal
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// Returns the number of `?` markers and whether `*` occurs, or `None` if the
/// pattern contains a literal character.
pub(super) fn pure_glob_shape(pattern: &str) -> Option<(usize, bool)> {
    let mut questions = 0;
    let mut star = false;
    for character in pattern.chars() {
        match character {
            '?' => questions += 1,
            '*' => star = true,
            _ => return None,
        }
    }
    Some((questions, star))
}

/// Iterative greedy glob matching over Unicode scalar values. It has no regex
/// compilation/allocation and uses a remembered `*` position for backtracking.
pub(super) fn glob_matches_compiled(pattern: &[char], value: &str) -> bool {
    let value: Vec<char> = value.chars().collect();
    let (mut pattern_index, mut value_index) = (0_usize, 0_usize);
    let (mut star, mut retry_value) = (None, 0_usize);
    while value_index < value.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == value[value_index])
        {
            pattern_index += 1;
            value_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star = Some(pattern_index);
            pattern_index += 1;
            retry_value = value_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            retry_value += 1;
            value_index = retry_value;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

pub(super) fn fold(value: &str) -> String {
    // Canonical composition makes NFD names from macOS and NFC input agree,
    // and lowercasing after it keeps the indexed text and queries symmetrical.
    value.to_lowercase().nfc().collect()
}
