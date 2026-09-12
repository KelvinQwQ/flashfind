//! Query execution against the FTS5 candidate index.

use anyhow::Result;
use rusqlite::params;
use std::path::PathBuf;

use super::query::{parse_expression, Expr};
use super::{Index, Kind, SearchPage, SearchResult};

impl Index {
    /// Searches a case-insensitive Unicode glob term. `*` matches zero or more
    /// characters and `?` exactly one. A longest literal fragment drives FTS5;
    /// the glob itself is always verified in Rust, so FTS never changes meaning.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchResult>> {
        let query = fold(query.trim());
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        // The requested page size drives candidate collection. This keeps the
        // 200-row TUI first page cheap while allowing a CLI/user to page much
        // further than 200 without silently losing indexed matches.
        let candidate_limit = limit.saturating_mul(6).clamp(256, 50_000) as i64;
        let literal = longest_literal(&query);
        let mut candidates = Vec::new();
        if literal.chars().count() >= 3 {
            let mut statement = self.connection.prepare(
                "SELECT f.path, f.kind, f.size, f.modified, f.name_folded, f.name_folded
                 FROM file_grams g JOIN files f ON f.id = g.rowid
                 WHERE g.name_folded MATCH ?1
                 LIMIT ?2",
            )?;
            let rows = statement.query_map(
                params![fts_phrase(&literal), candidate_limit],
                row_from_query,
            )?;
            for row in rows {
                candidates.push(row?);
            }
        } else if !literal.is_empty() {
            // One/two-character text is deliberately supported. It cannot use
            // a trigram index, so SQLite stops as soon as it has a bounded
            // candidate set; the asynchronous TUI keeps this off the UI thread.
            let pattern = like_contains_pattern(&literal);
            let mut statement = self.connection.prepare(
                "SELECT path, kind, size, modified, name_folded, name_folded FROM files
                 WHERE name_folded LIKE ?1 ESCAPE '\\'
                 LIMIT ?2",
            )?;
            let rows = statement.query_map(params![pattern, candidate_limit], row_from_query)?;
            for row in rows {
                candidates.push(row?);
            }
        } else {
            // A pure wildcard is valid. Its minimum-length predicate is cheap,
            // returns immediately for `*`, and avoids an unbounded Rust scan.
            let (question_marks, has_star) = pure_glob_shape(&query).expect("query has no literal");
            let operator = if has_star { ">=" } else { "=" };
            let sql = format!(
                "SELECT path, kind, size, modified, name_folded, name_folded FROM files
                 WHERE length(name_folded) {operator} ?1
                 LIMIT ?2"
            );
            let mut statement = self.connection.prepare(&sql)?;
            let rows = statement.query_map(
                params![question_marks as i64, candidate_limit],
                row_from_query,
            )?;
            for row in rows {
                candidates.push(row?);
            }
        }
        let compiled_glob = query
            .contains(['*', '?'])
            .then(|| query.chars().collect::<Vec<_>>());
        candidates.retain(|(_, _, _, _, name, _)| match &compiled_glob {
            Some(pattern) => glob_matches_compiled(pattern, name),
            None => name.contains(&query),
        });
        candidates.sort_by_key(|candidate| std::cmp::Reverse(score(&literal, &candidate.4)));
        Ok(candidates
            .into_iter()
            .take(limit)
            .map(search_result)
            .collect())
    }

    /// Evaluates a parsed query expression. `&` intersects, `|` unions, and
    /// results are ranked by how many terms matched.
    pub fn search_expression(&self, expression: &str, limit: usize) -> Result<Vec<SearchResult>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let parsed = parse_expression(expression)?;
        // Intersection quality stays high without letting a multi-term query
        // inflate each term's candidate list into tens of thousands of rows.
        let candidate_limit = limit.saturating_mul(4).clamp(256, 40_000);
        let mut results = self
            .evaluate(&parsed, candidate_limit)?
            .into_values()
            .collect::<Vec<_>>();
        results.sort_by_key(|(_, matches)| std::cmp::Reverse(*matches));
        Ok(results
            .into_iter()
            .take(limit)
            .map(|(result, _)| result)
            .collect())
    }

    /// Evaluates an expression tree into path-keyed results with a match count.
    ///
    /// A `Term` contributes one match per hit; `And` intersects the path sets
    /// and sums the counts of the terms that matched; `Or` unions them and
    /// keeps the best count for each path.
    fn evaluate(
        &self,
        expression: &Expr,
        candidate_limit: usize,
    ) -> Result<std::collections::BTreeMap<PathBuf, (SearchResult, u16)>> {
        use std::collections::BTreeMap;
        Ok(match expression {
            Expr::Term(term) => self
                .search(term, candidate_limit)?
                .into_iter()
                .map(|result| {
                    let path = result.path.clone();
                    (path, (result, 1_u16))
                })
                .collect(),
            Expr::And(children) => {
                let mut children = children.iter();
                let Some(first) = children.next() else {
                    return Ok(BTreeMap::new());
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
                                .map(|(_, next)| (path, (result, score + next)))
                        })
                        .collect();
                }
                intersection
            }
            Expr::Or(children) => {
                let mut union = BTreeMap::new();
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

    /// Returns a stable slice of an expression result. `has_more` is exact for
    /// the requested bounded result window and lets a TUI load subsequent pages
    /// instead of exposing a hidden 200-result ceiling.
    pub fn search_expression_page(
        &self,
        expression: &str,
        offset: usize,
        limit: usize,
    ) -> Result<SearchPage> {
        if limit == 0 {
            return Ok(SearchPage {
                results: Vec::new(),
                has_more: false,
            });
        }
        let requested = offset.saturating_add(limit).saturating_add(1).min(10_001);
        let mut results = self.search_expression(expression, requested)?;
        let has_more = results.len() > offset.saturating_add(limit);
        let start = offset.min(results.len());
        let end = start.saturating_add(limit).min(results.len());
        results = results.drain(start..end).collect();
        Ok(SearchPage { results, has_more })
    }
}

fn search_result(
    (path, kind, size, modified, _, _): (String, Kind, u64, Option<i64>, String, String),
) -> SearchResult {
    SearchResult {
        path: PathBuf::from(path),
        kind,
        size,
        modified,
    }
}

fn row_from_query(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, Kind, u64, Option<i64>, String, String)> {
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

fn score(query: &str, name: &str) -> u8 {
    if name == query {
        3
    } else if name.starts_with(query) {
        2
    } else if name.contains(query) {
        1
    } else {
        0
    }
}

pub(super) fn fold(value: &str) -> String {
    value.to_lowercase()
}
