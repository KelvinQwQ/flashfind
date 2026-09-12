//! SQLite schema definition and migrations.

use anyhow::Result;
use rusqlite::Connection;

/// Creates the current schema when absent, then migrates older layouts.
///
/// Kept separate from `Index::open` so the open path only deals with
/// connection setup and the schema can evolve with its own tests.
pub(super) fn initialize(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(
        r#"
            CREATE TABLE IF NOT EXISTS files (
                id          INTEGER PRIMARY KEY,
                path        TEXT NOT NULL UNIQUE,
                name        TEXT NOT NULL,
                name_folded TEXT NOT NULL,
                kind        TEXT NOT NULL,
                size        INTEGER NOT NULL,
                modified    INTEGER,
                root        TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS roots (
                root        TEXT PRIMARY KEY,
                added        INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS files_root ON files(root);
            CREATE VIRTUAL TABLE IF NOT EXISTS file_grams USING fts5(
                name_folded, tokenize='trigram', content='files', content_rowid='id'
            );
            CREATE TRIGGER IF NOT EXISTS files_ai AFTER INSERT ON files BEGIN
                INSERT INTO file_grams(rowid, name_folded) VALUES (new.id, new.name_folded);
            END;
            CREATE TRIGGER IF NOT EXISTS files_ad AFTER DELETE ON files BEGIN
                INSERT INTO file_grams(file_grams, rowid, name_folded) VALUES ('delete', old.id, old.name_folded);
            END;
            CREATE TRIGGER IF NOT EXISTS files_au AFTER UPDATE ON files BEGIN
                INSERT INTO file_grams(file_grams, rowid, name_folded) VALUES ('delete', old.id, old.name_folded);
                INSERT INTO file_grams(rowid, name_folded) VALUES (new.id, new.name_folded);
            END;
            "#,
    )?;
    migrate_compact_schema(connection)
}

/// Rebuilds prior schemas into the compact name-only layout. This removes the
/// obsolete path-folded copy and explicit hex trigram text without weakening
/// substring lookup: FTS5's native trigram tokenizer indexes name_folded.
fn migrate_compact_schema(connection: &mut Connection) -> Result<()> {
    let columns = table_columns(connection, "files")?;
    let fts_is_current = table_columns(connection, "file_grams")?
        .iter()
        .any(|column| column == "name_folded");
    let files_are_current = columns
        == [
            "id",
            "path",
            "name",
            "name_folded",
            "kind",
            "size",
            "modified",
            "root",
        ];
    if files_are_current && fts_is_current {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    transaction.execute_batch(
        "DROP TRIGGER IF EXISTS files_ai;
         DROP TRIGGER IF EXISTS files_ad;
         DROP TRIGGER IF EXISTS files_au;
         DROP TABLE IF EXISTS file_grams;
         CREATE TABLE files_current (
            id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
            name_folded TEXT NOT NULL, kind TEXT NOT NULL, size INTEGER NOT NULL,
            modified INTEGER, root TEXT NOT NULL
         );
         INSERT INTO files_current(id, path, name, name_folded, kind, size, modified, root)
         SELECT id, path, name, name_folded, kind, size, modified, root FROM files;
         DROP TABLE files;
         ALTER TABLE files_current RENAME TO files;
         CREATE INDEX files_root ON files(root);
         CREATE VIRTUAL TABLE file_grams USING fts5(
            name_folded, tokenize='trigram', content='files', content_rowid='id'
         );
         CREATE TRIGGER files_ai AFTER INSERT ON files BEGIN
            INSERT INTO file_grams(rowid, name_folded) VALUES (new.id, new.name_folded);
         END;
         CREATE TRIGGER files_ad AFTER DELETE ON files BEGIN
            INSERT INTO file_grams(file_grams, rowid, name_folded) VALUES ('delete', old.id, old.name_folded);
         END;
         CREATE TRIGGER files_au AFTER UPDATE ON files BEGIN
            INSERT INTO file_grams(file_grams, rowid, name_folded) VALUES ('delete', old.id, old.name_folded);
            INSERT INTO file_grams(rowid, name_folded) VALUES (new.id, new.name_folded);
         END;
         INSERT INTO file_grams(file_grams) VALUES ('rebuild');",
    )?;
    transaction.commit()?;
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<String>> {
    Ok(connection
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
/// Generates overlapping Unicode-character trigrams as safe ASCII FTS tokens.
/// FTS intersects all tokens, producing a compact candidate set; Rust then
/// verifies the exact substring. Hex encoding keeps separators and CJK valid
/// query terms under SQLite's tokenizer.
pub(super) fn grams(value: &str) -> String {
    let chars: Vec<_> = value.chars().collect();
    if chars.len() < 3 {
        return format!("g{}", hex(value.as_bytes()));
    }
    chars
        .windows(3)
        .map(|window| {
            let gram: String = window.iter().collect();
            format!("g{}", hex(gram.as_bytes()))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 15) as usize] as char);
    }
    output
}
