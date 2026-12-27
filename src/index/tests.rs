//! Index tests shared across the schema, scan, and search submodules.

use super::query::{parse_expression, Expr};
use super::scan::unix_seconds;
use super::schema::grams;
use super::search::{
    fold, glob_matches_compiled, like_contains_pattern, longest_literal, pure_glob_shape,
};
use super::*;
use rusqlite::{params, Connection};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn makes_overlapping_trigrams() {
    assert_eq!(grams("flash"), "g666c61 g6c6173 g617368");
}

#[test]
fn matches_unicode_globs_and_extracts_an_anchor() {
    assert!(glob_matches_compiled(
        &"*.pdf".chars().collect::<Vec<_>>(),
        "季度报告.pdf"
    ));
    assert!(glob_matches_compiled(
        &"项目?告.*".chars().collect::<Vec<_>>(),
        "项目报告.md"
    ));
    assert!("季度报告.pdf".contains("报告"));
    assert!(!glob_matches_compiled(
        &"a?c".chars().collect::<Vec<_>>(),
        "ac"
    ));
    assert_eq!(longest_literal("*.tar?gz"), ".tar");
    assert_eq!(pure_glob_shape("*??"), Some((2, true)));
    assert_eq!(pure_glob_shape("?"), Some((1, false)));
    assert_eq!(like_contains_pattern("100%_done"), "%100\\%\\_done%");
}

#[test]
fn parses_and_before_or_with_quoted_terms() {
    assert_eq!(
        parse_expression("report & \"quarterly final\" | invoice").unwrap(),
        Expr::Or(vec![
            Expr::And(vec![
                Expr::Term("report".to_owned()),
                Expr::Term("quarterly final".to_owned()),
            ]),
            Expr::Term("invoice".to_owned()),
        ])
    );
    // `&` binds tighter than `|`.
    assert_eq!(
        parse_expression("a | b & c").unwrap(),
        Expr::Or(vec![
            Expr::Term("a".to_owned()),
            Expr::And(vec![Expr::Term("b".to_owned()), Expr::Term("c".to_owned())]),
        ])
    );
    assert!(parse_expression("report | ").is_err());
}

#[test]
fn migrates_old_path_gram_index_to_name_only_index() {
    let database = std::env::temp_dir().join(format!(
        "flashfind-migration-test-{}-{}.sqlite",
        std::process::id(),
        unix_seconds(SystemTime::now()).unwrap_or_default()
    ));
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE files (
                id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, path_folded TEXT NOT NULL,
                name TEXT NOT NULL, name_folded TEXT NOT NULL, grams TEXT NOT NULL,
                kind TEXT NOT NULL, size INTEGER NOT NULL, modified INTEGER, root TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE file_grams USING fts5(
                grams, tokenize='unicode61', content='files', content_rowid='id'
            );
            CREATE TRIGGER files_ai AFTER INSERT ON files BEGIN
                INSERT INTO file_grams(rowid, grams) VALUES (new.id, new.grams);
            END;",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO files(path, path_folded, name, name_folded, grams, kind, size, root)
             VALUES(?1, ?2, ?3, ?4, ?5, 'directory', 0, ?6)",
            params![
                "/root/report-dir",
                "/root/report-dir",
                "report-dir",
                "report-dir",
                grams("/root/report-dir"),
                "/root"
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO files(path, path_folded, name, name_folded, grams, kind, size, root)
             VALUES(?1, ?2, ?3, ?4, ?5, 'file', 0, ?6)",
            params![
                "/root/report-dir/unrelated.txt",
                "/root/report-dir/unrelated.txt",
                "unrelated.txt",
                "unrelated.txt",
                grams("/root/report-dir/unrelated.txt"),
                "/root"
            ],
        )
        .unwrap();
    drop(connection);
    let mut index = Index::open(&database).unwrap();
    let results = index.search("report", 10).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].path, PathBuf::from("/root/report-dir"));
    // The key regression: a migrated old `grams NOT NULL` table must now
    // accept newly indexed entries instead of marking every path skipped.
    let directory = std::env::temp_dir().join(format!(
        "flashfind-post-migration-{}-{}",
        std::process::id(),
        unix_seconds(SystemTime::now()).unwrap_or_default()
    ));
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("new-report.txt"), "x").unwrap();
    assert_eq!(index.index_root(&directory).unwrap().skipped, 0);
    assert!(index
        .search("new-report", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("new-report.txt")));
    let _ = fs::remove_dir_all(directory);
    let _ = fs::remove_file(database);
}

#[test]
fn migrates_transitional_name_column_with_old_fts_column() {
    let database = std::env::temp_dir().join(format!(
        "flashfind-transition-test-{}-{}.sqlite",
        std::process::id(),
        unix_seconds(SystemTime::now()).unwrap_or_default()
    ));
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE files (
                id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, path_folded TEXT NOT NULL,
                name TEXT NOT NULL, name_folded TEXT NOT NULL, name_grams TEXT NOT NULL,
                kind TEXT NOT NULL, size INTEGER NOT NULL, modified INTEGER, root TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE file_grams USING fts5(
                grams, tokenize='unicode61', content='files', content_rowid='id'
            );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO files(path, path_folded, name, name_folded, name_grams, kind, size, root)
             VALUES(?1, ?2, ?3, ?4, ?5, 'file', 0, ?6)",
            params![
                "/root/needle.txt",
                "/root/needle.txt",
                "needle.txt",
                "needle.txt",
                grams("needle.txt"),
                "/root"
            ],
        )
        .unwrap();
    drop(connection);
    let index = Index::open(&database).unwrap();
    assert_eq!(index.search("needle", 10).unwrap().len(), 1);
    let _ = fs::remove_file(database);
}

#[test]
fn pages_results_and_reports_root_entry_count() {
    let mut index = Index::open(":memory:").unwrap();
    let dir = std::env::temp_dir().join(format!(
        "flashfind-page-test-{}-{}",
        std::process::id(),
        unix_seconds(SystemTime::now()).unwrap_or_default()
    ));
    fs::create_dir_all(&dir).unwrap();
    for number in 0..7 {
        fs::write(dir.join(format!("page-{number}.txt")), "x").unwrap();
    }
    index.index_root(&dir).unwrap();
    let first = index
        .search_expression_page("page", 0, 3, SortKey::Relevance)
        .unwrap();
    assert_eq!(first.results.len(), 3);
    assert!(first.has_more);
    let second = index
        .search_expression_page("page", 3, 3, SortKey::Relevance)
        .unwrap();
    assert_eq!(second.results.len(), 3);
    assert!(second.has_more);
    let roots = index.root_summaries().unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].entries, 8); // root directory plus seven files
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn search_uses_case_folded_substring() {
    let mut index = Index::open(":memory:").unwrap();
    let dir = std::env::temp_dir().join(format!("flashfind-test-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Résumé-Report.txt"), "x").unwrap();
    fs::write(dir.join("项目报告.md"), "x").unwrap();
    fs::create_dir_all(dir.join("report-directory")).unwrap();
    fs::write(dir.join("report-directory").join("unrelated.txt"), "x").unwrap();
    index.index_root(&dir).unwrap();
    assert!(index
        .search("report", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("Résumé-Report.txt")));
    assert!(index
        .search("项目报", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("项目报告.md")));
    assert!(index
        .search("*.txt", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("Résumé-Report.txt")));
    let directory_matches = index.search("report-directory", 10).unwrap();
    assert_eq!(directory_matches.len(), 1);
    assert!(directory_matches[0].path.ends_with("report-directory"));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn removes_only_the_requested_directory_subtree() {
    let root = std::env::temp_dir().join(format!("flashfind-subtree-range-{}", std::process::id()));
    let target = root.join("tree");
    let sibling = root.join("tree2");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(target.join("literal_%_name.txt"), "x").unwrap();
    fs::write(sibling.join("keep.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    fs::remove_dir_all(&target).unwrap();
    index.refresh_subtree(&target, &root).unwrap();
    assert!(index.search("literal", 10).unwrap().is_empty());
    assert!(index
        .search("keep", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("tree2/keep.txt")));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn refreshes_multiple_files_in_one_batch() {
    let root = std::env::temp_dir().join(format!("flashfind-batch-test-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let changed = root.join("changed.txt");
    let removed = root.join("removed.txt");
    fs::write(&changed, "x").unwrap();
    fs::write(&removed, "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    fs::write(&changed, "updated").unwrap();
    fs::remove_file(&removed).unwrap();
    index
        .refresh_paths(vec![changed.clone(), removed.clone()], &root)
        .unwrap();
    assert_eq!(
        index
            .search("changed", 10)
            .unwrap()
            .into_iter()
            .find(|result| result.path == changed)
            .unwrap()
            .size,
        7
    );
    assert!(index.search("removed", 10).unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn rejects_overlapping_index_roots() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-overlap-test-{}-{nonce}",
        std::process::id()
    ));
    let child = root.join("child");
    fs::create_dir_all(&child).unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    assert!(index.index_root(&root).is_ok());
    assert!(index.index_root(&child).is_err());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn refreshes_a_deep_directory_subtree_without_rebuilding_its_root() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-subtree-test-{}-{nonce}",
        std::process::id()
    ));
    let parent = root.join("one/two/three/four");
    fs::create_dir_all(&parent).unwrap();
    fs::write(root.join("unrelated-keep.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();

    let added = parent.join("added-tree");
    fs::create_dir_all(added.join("nested/deeper")).unwrap();
    fs::write(added.join("nested/deeper/needle.txt"), "x").unwrap();
    let stats = index.refresh_subtree(&added, &root).unwrap();
    assert_eq!(stats.indexed, 4); // directory, nested, deeper, and file
    assert!(index
        .search("needle", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("added-tree/nested/deeper/needle.txt")));

    let renamed = parent.join("renamed-tree");
    fs::rename(&added, &renamed).unwrap();
    // Rename notifications can arrive as independent old/new paths.
    index.refresh_subtree(&added, &root).unwrap();
    index.refresh_subtree(&renamed, &root).unwrap();
    let results = index.search("needle", 10).unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0]
        .path
        .ends_with("renamed-tree/nested/deeper/needle.txt"));
    assert!(index
        .search("unrelated-keep", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("unrelated-keep.txt")));

    fs::remove_dir_all(&renamed).unwrap();
    index.refresh_subtree(&renamed, &root).unwrap();
    assert!(index.search("needle", 10).unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn excludes_configured_globs_from_indexing() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-exclude-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("node_modules")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("node_modules/keep.txt"), "x").unwrap();
    fs::write(root.join("src/app.tmp"), "x").unwrap();
    fs::write(root.join("src/main.rs"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.set_exclusions(vec!["node_modules".into(), "*.tmp".into()]);
    index.index_root(&root).unwrap();
    assert!(index.search("keep", 10).unwrap().is_empty());
    assert!(index.search("app", 10).unwrap().is_empty());
    assert!(index
        .search("main", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("src/main.rs")));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn incremental_refresh_skips_excluded_paths() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-exclude-refresh-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("kept.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.set_exclusions(vec!["*.log".into()]);
    index.index_root(&root).unwrap();

    let ignored = root.join("noise.log");
    fs::write(&ignored, "x").unwrap();
    index.refresh_paths(vec![ignored], &root).unwrap();
    assert!(index.search("noise", 10).unwrap().is_empty());

    let kept = root.join("added.txt");
    fs::write(&kept, "x").unwrap();
    index.refresh_paths(vec![kept.clone()], &root).unwrap();
    assert!(index
        .search("added", 10)
        .unwrap()
        .iter()
        .any(|result| result.path == kept));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn page_cache_is_invalidated_by_writes() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-page-cache-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cached-1.txt"), "x").unwrap();
    fs::write(root.join("cached-2.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    assert_eq!(
        index
            .search_expression_page("cached", 0, 10, SortKey::Relevance)
            .unwrap()
            .results
            .len(),
        2
    );

    let added = root.join("cached-3.txt");
    fs::write(&added, "x").unwrap();
    index.refresh_paths(vec![added.clone()], &root).unwrap();
    let after = index
        .search_expression_page("cached", 0, 10, SortKey::Relevance)
        .unwrap();
    assert_eq!(after.results.len(), 3);
    assert!(after.results.iter().any(|result| result.path == added));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn paged_results_match_the_full_ranking() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-page-match-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    for number in 0..11 {
        fs::write(root.join(format!("paged-{number:02}.txt")), "x").unwrap();
    }
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();

    let full = index
        .search_expression("paged", 100)
        .unwrap()
        .into_iter()
        .map(|result| result.path)
        .collect::<Vec<_>>();
    let mut paged = Vec::new();
    let mut offset = 0;
    loop {
        let page = index
            .search_expression_page("paged", offset, 3, SortKey::Relevance)
            .unwrap();
        paged.extend(page.results.iter().map(|result| result.path.clone()));
        if !page.has_more || page.results.is_empty() {
            break;
        }
        offset += page.results.len();
    }
    assert_eq!(paged, full);
    let _ = fs::remove_dir_all(root);
}

fn reference_glob(pattern: &[char], value: &[char]) -> bool {
    match pattern.split_first() {
        None => value.is_empty(),
        Some(('*', rest)) => (0..=value.len()).any(|skip| reference_glob(rest, &value[skip..])),
        Some(('?', rest)) => !value.is_empty() && reference_glob(rest, &value[1..]),
        Some((&literal, rest)) => {
            value.first() == Some(&literal) && reference_glob(rest, &value[1..])
        }
    }
}

fn expand(prefixes: &[Vec<char>], alphabet: &[char]) -> Vec<Vec<char>> {
    let mut next = Vec::new();
    for prefix in prefixes {
        for &character in alphabet {
            let mut extended = prefix.clone();
            extended.push(character);
            next.push(extended);
        }
    }
    next
}

#[test]
fn glob_matcher_agrees_with_a_recursive_reference() {
    let alphabet = ['a', 'b', '*', '?'];
    let mut patterns = Vec::new();
    let mut level = vec![Vec::<char>::new()];
    for _ in 0..=3 {
        patterns.extend(level.iter().cloned());
        level = expand(&level, &alphabet);
    }
    let mut values = Vec::new();
    let mut level = vec![Vec::<char>::new()];
    for _ in 0..=3 {
        values.extend(level.iter().cloned());
        level = expand(&level, &['a', 'b']);
    }
    assert!(patterns.len() > 64 && values.len() > 8);
    for pattern in &patterns {
        for value in &values {
            let text: String = value.iter().collect();
            assert_eq!(
                glob_matches_compiled(pattern, &text),
                reference_glob(pattern, value),
                "pattern={pattern:?} value={text:?}"
            );
        }
    }
}

#[test]
fn removes_a_registered_root_and_its_entries() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-remove-root-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("removable.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    assert_eq!(index.root_summaries().unwrap().len(), 1);

    assert!(index.remove_root(&root).unwrap());
    assert!(index.root_summaries().unwrap().is_empty());
    assert!(index.search("removable", 10).unwrap().is_empty());
    // Removing an unregistered root is a no-op, not an error.
    assert!(!index.remove_root(&root).unwrap());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn parses_parentheses_with_correct_precedence() {
    assert_eq!(
        parse_expression("(a | b) & c").unwrap(),
        Expr::And(vec![
            Expr::Or(vec![Expr::Term("a".into()), Expr::Term("b".into())]),
            Expr::Term("c".into()),
        ])
    );
    assert_eq!(
        parse_expression("a & (b | c)").unwrap(),
        Expr::And(vec![
            Expr::Term("a".into()),
            Expr::Or(vec![Expr::Term("b".into()), Expr::Term("c".into())]),
        ])
    );
    assert_eq!(parse_expression("((a))").unwrap(), Expr::Term("a".into()));
    assert!(parse_expression("(a | b").is_err());
    assert!(parse_expression("()").is_err());
    assert!(parse_expression("a & (b | )").is_err());
}

#[test]
fn relevance_orders_exact_then_prefix_then_substring() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-rank-test-{}-{nonce}",
        std::process::id()
    ));
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("strawberry.txt"), "x").unwrap();
    fs::write(root.join("berry-pie.txt"), "x").unwrap();
    fs::write(root.join("berry"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    let names = index
        .search_expression_sorted("berry", 10, SortKey::Relevance)
        .unwrap()
        .into_iter()
        .filter_map(|result| {
            result
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect::<Vec<_>>();
    assert_eq!(names, ["berry", "berry-pie.txt", "strawberry.txt"]);
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn index_root_preserves_symlink_spelling_and_rejects_alias_overlap() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "flashfind-symlink-root-test-{}-{nonce}",
        std::process::id()
    ));
    let real = base.join("real-root");
    let link = base.join("link-root");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("symlink-needle.txt"), "x").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&link).unwrap();
    let results = index.search("symlink-needle", 10).unwrap();
    assert!(results.iter().any(|result| result.path.starts_with(&link)));
    assert!(results.iter().all(|result| !result.path.starts_with(&real)));
    // The same physical directory through its real spelling is an overlap.
    assert!(index.index_root(&real).is_err());
    // Removing via the other spelling finds the stored symlink root.
    assert!(index.remove_root(&real).unwrap());
    assert!(index.root_summaries().unwrap().is_empty());
    let _ = fs::remove_dir_all(base);
}

#[test]
fn prepare_root_cleans_dot_segments_without_losing_the_root() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-clean-root-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("child")).unwrap();
    let index = Index::open(":memory:").unwrap();
    let resolved = index.prepare_root(root.join("child/..")).unwrap();
    assert_eq!(resolved, root);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn schema_v3_removes_missing_lossy_aliases_but_keeps_real_names() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let work = std::env::temp_dir().join(format!(
        "flashfind-lossy-migration-test-{}-{nonce}",
        std::process::id()
    ));
    let files = work.join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("genuine-\u{FFFD}.txt"), "x").unwrap();
    fs::write(files.join("normal.txt"), "x").unwrap();
    let database = work.join("index.sqlite3");
    {
        let mut index = Index::open(&database).unwrap();
        index.index_root(&files).unwrap();
    }
    {
        let connection = Connection::open(&database).unwrap();
        let root: String = connection
            .query_row("SELECT root FROM roots LIMIT 1", [], |row| row.get(0))
            .unwrap();
        let alias = files.join("ghost-\u{FFFD}.txt");
        connection
            .execute(
                "INSERT INTO files(path, name, name_folded, kind, size, modified, root)
                 VALUES (?1, ?2, ?3, 'file', 1, NULL, ?4)",
                params![
                    alias.to_string_lossy(),
                    "ghost-\u{FFFD}.txt",
                    "ghost-\u{FFFD}.txt",
                    root
                ],
            )
            .unwrap();
        connection.pragma_update(None, "user_version", 1).unwrap();
    }
    let index = Index::open(&database).unwrap();
    assert!(index.search("ghost", 10).unwrap().is_empty());
    assert_eq!(index.search("genuine", 10).unwrap().len(), 1);
    let _ = fs::remove_dir_all(work);
}

#[test]
fn unicode_names_match_across_nfc_and_nfd() {
    assert_eq!(fold("Cafe\u{301}"), fold("CAFÉ"));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-unicode-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    // Decomposed (NFD) name as produced by some macOS filesystems.
    fs::write(root.join("Cafe\u{301}.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    let matches = index.search("CAFÉ", 10).unwrap();
    assert_eq!(matches.len(), 1);
    assert!(matches[0].path.ends_with("Cafe\u{301}.txt"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn schema_v2_recomputes_legacy_folded_names() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-migrate-nfc-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("Cafe\u{301}.txt"), "x").unwrap();
    let database = root.join("index.sqlite3");
    {
        let mut index = Index::open(&database).unwrap();
        index.index_root(&root).unwrap();
        assert_eq!(index.search("CAFÉ", 10).unwrap().len(), 1);
    }
    // Emulate a v1 index written by an older build (lowercase only, no NFC).
    {
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE files SET name_folded = 'cafe\u{301}.txt' WHERE name_folded = 'café.txt'",
                [],
            )
            .unwrap();
        connection.pragma_update(None, "user_version", 1).unwrap();
    }
    let index = Index::open(&database).unwrap();
    assert_eq!(index.search("CAFÉ", 10).unwrap().len(), 1);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn name_sort_uses_entry_name_across_directories() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-name-sort-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("z")).unwrap();
    fs::write(root.join("a").join("zzz.txt"), "x").unwrap();
    fs::write(root.join("z").join("aaa.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    let names = index
        .search_expression_sorted("*.txt", 10, SortKey::Name)
        .unwrap()
        .into_iter()
        .filter_map(|result| {
            result
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect::<Vec<_>>();
    assert_eq!(names, ["aaa.txt", "zzz.txt"]);
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn non_utf8_names_are_skipped_without_failing_the_root() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-nonutf8-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    // Two different invalid names that both collapse to the same lossy string.
    fs::write(root.join(OsStr::from_bytes(b"bad-\xff.txt")), "x").unwrap();
    fs::write(root.join(OsStr::from_bytes(b"bad-\xfe.txt")), "x").unwrap();
    fs::write(root.join("good.txt"), "x").unwrap();
    let mut index = Index::open(":memory:").unwrap();
    let stats = index.index_root(&root).unwrap();
    assert_eq!(stats.skipped, 2);
    assert!(index
        .search("good", 10)
        .unwrap()
        .iter()
        .any(|result| result.path.ends_with("good.txt")));
    assert!(index.search("bad", 10).unwrap().is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sorts_results_by_name_and_size() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-sort-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("sorted-b.txt"), vec![0_u8; 30]).unwrap();
    fs::write(root.join("sorted-a.txt"), vec![0_u8; 10]).unwrap();
    fs::write(root.join("sorted-c.txt"), vec![0_u8; 20]).unwrap();
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();

    let by_name = index
        .search_expression_sorted("sorted", 10, SortKey::Name)
        .unwrap()
        .into_iter()
        .map(|result| {
            result
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(by_name, ["sorted-a.txt", "sorted-b.txt", "sorted-c.txt"]);

    let by_size = index
        .search_expression_sorted("sorted", 10, SortKey::Size)
        .unwrap()
        .into_iter()
        .map(|result| result.size)
        .collect::<Vec<_>>();
    assert_eq!(by_size, [30, 20, 10]);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn pure_term_top_k_matches_full_relevance_window() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-top-k-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("berry-dir")).unwrap();
    for name in [
        "berry",
        "berry-alpha.txt",
        "berry-beta.txt",
        "blueberry.txt",
        "raspberry.txt",
        "strawberry.txt",
        "winterberry.txt",
    ] {
        fs::write(root.join(name), "x").unwrap();
    }
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();

    let mut expected = vec![
        (3_u8, root.join("berry")),
        (2, root.join("berry-alpha.txt")),
        (2, root.join("berry-beta.txt")),
        (2, root.join("berry-dir")),
        (1, root.join("blueberry.txt")),
        (1, root.join("raspberry.txt")),
        (1, root.join("strawberry.txt")),
        (1, root.join("winterberry.txt")),
    ];
    expected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let expected_paths = expected
        .into_iter()
        .map(|(_, path)| path)
        .collect::<Vec<_>>();

    let full = index
        .search_expression_sorted("berry", 100, SortKey::Relevance)
        .unwrap()
        .into_iter()
        .map(|result| result.path)
        .collect::<Vec<_>>();
    assert_eq!(full.as_slice(), expected_paths.as_slice());

    for limit in [1, 2, 3, 5, expected_paths.len(), 100] {
        let limited = index
            .search_expression_sorted("berry", limit, SortKey::Relevance)
            .unwrap()
            .into_iter()
            .map(|result| result.path)
            .collect::<Vec<_>>();
        assert_eq!(
            limited.as_slice(),
            &expected_paths[..limit.min(expected_paths.len())],
            "limit={limit}"
        );
    }
    let direct = index
        .search("berry", 5)
        .unwrap()
        .into_iter()
        .map(|result| result.path)
        .collect::<Vec<_>>();
    assert_eq!(direct.as_slice(), &expected_paths[..5]);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn single_term_sorts_and_pages_consistently() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-single-sort-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    let base = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let files = [
        ("sortkey-alpha.txt", 10_u8, 40_u64),
        ("sortkey-beta.txt", 30, 40),
        ("sortkey-gamma.txt", 20, 30),
        ("sortkey-delta.txt", 30, 20),
        ("sortkey-epsilon.txt", 5, 10),
    ];
    for &(name, size, modified_offset) in &files {
        let path = root.join(name);
        fs::write(&path, vec![0_u8; usize::from(size)]).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(base + std::time::Duration::from_secs(modified_offset))
            .unwrap();
    }
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();

    let expected =
        |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|name| root.join(name)).collect() };
    let name_order = expected(&[
        "sortkey-alpha.txt",
        "sortkey-beta.txt",
        "sortkey-delta.txt",
        "sortkey-epsilon.txt",
        "sortkey-gamma.txt",
    ]);
    let size_order = expected(&[
        "sortkey-beta.txt",
        "sortkey-delta.txt",
        "sortkey-gamma.txt",
        "sortkey-alpha.txt",
        "sortkey-epsilon.txt",
    ]);
    let modified_order = expected(&[
        "sortkey-alpha.txt",
        "sortkey-beta.txt",
        "sortkey-gamma.txt",
        "sortkey-delta.txt",
        "sortkey-epsilon.txt",
    ]);

    for (sort, expected_paths) in [
        (SortKey::Name, &name_order),
        (SortKey::Size, &size_order),
        (SortKey::Modified, &modified_order),
    ] {
        let sorted = index
            .search_expression_sorted("sortkey", 100, sort)
            .unwrap()
            .into_iter()
            .map(|result| result.path)
            .collect::<Vec<_>>();
        assert_eq!(
            sorted.as_slice(),
            expected_paths.as_slice(),
            "sort={sort:?}"
        );

        let limited = index
            .search_expression_sorted("sortkey", 3, sort)
            .unwrap()
            .into_iter()
            .map(|result| result.path)
            .collect::<Vec<_>>();
        assert_eq!(
            limited.as_slice(),
            &expected_paths[..3],
            "limited sort={sort:?}"
        );

        let mut paged = Vec::new();
        let mut offset = 0;
        loop {
            let page = index
                .search_expression_page("sortkey", offset, 2, sort)
                .unwrap();
            let has_more = page.has_more;
            let count = page.results.len();
            paged.extend(page.results.into_iter().map(|result| result.path));
            if !has_more || count == 0 {
                break;
            }
            offset += count;
        }
        assert_eq!(
            paged.as_slice(),
            expected_paths.as_slice(),
            "paged sort={sort:?}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn refresh_paths_updates_and_removes_multiple_entries() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "flashfind-refresh-paths-test-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    let keep_a = root.join("refreshterm-keep-a.txt");
    let keep_b = root.join("refreshterm-keep-b.txt");
    let gone_a = root.join("refreshterm-gone-a.txt");
    let gone_b = root.join("refreshterm-gone-b.txt");
    for path in [&keep_a, &keep_b, &gone_a, &gone_b] {
        fs::write(path, "x").unwrap();
    }
    let mut index = Index::open(":memory:").unwrap();
    index.index_root(&root).unwrap();
    assert_eq!(index.search("refreshterm", 10).unwrap().len(), 4);

    fs::write(&keep_a, "updated").unwrap();
    fs::write(&keep_b, "updated-again").unwrap();
    fs::remove_file(&gone_a).unwrap();
    fs::remove_file(&gone_b).unwrap();
    index
        .refresh_paths(
            vec![
                keep_a.clone(),
                keep_b.clone(),
                gone_a.clone(),
                gone_b.clone(),
            ],
            &root,
        )
        .unwrap();

    let mut results = index.search("refreshterm", 10).unwrap();
    results.sort_by(|a, b| a.path.cmp(&b.path));
    let summary = results
        .into_iter()
        .map(|result| (result.path, result.size))
        .collect::<Vec<_>>();
    assert_eq!(summary, vec![(keep_a, 7), (keep_b, 13)]);
    let _ = fs::remove_dir_all(root);
}
