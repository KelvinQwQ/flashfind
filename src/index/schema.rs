//! SQLite schema definition and migrations.

use anyhow::{bail, Result};
use rusqlite::Connection;

use super::search::fold;

/// Current on-disk schema revision, tracked via `PRAGMA user_version`.
///
/// Bump this whenever `initialize` or a migration changes the layout, and add
/// a matching step below. Stamping the version lets an already-current index
/// skip the shape inspection on every open.
pub(super) const SCHEMA_VERSION: i64 = 3;

/// Creates the schema when absent, then applies pending migrations.
///
/// Kept separate from `Index::open` so the open path only deals with
/// connection setup and the schema can evolve with its own tests. A database
/// written by a newer build is rejected instead of being silently misread.
pub(super) fn initialize(connection: &mut Connection) -> Result<()> {
    let mut version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    if version > SCHEMA_VERSION {
        bail!(
            "index schema version {version} is newer than this FlashFind build supports \
             ({SCHEMA_VERSION}); upgrade FlashFind instead of downgrading the index"
        );
    }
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
    if version < 1 {
        migrate_compact_schema(connection)?;
        connection.pragma_update(None, "user_version", 1)?;
        version = 1;
    }
    if version < 2 {
        normalize_folded_names(connection)?;
        connection.pragma_update(None, "user_version", 2)?;
        version = 2;
    }
    if version < 3 {
        remove_lossy_aliases(connection)?;
        connection.pragma_update(None, "user_version", 3)?;
    }
    Ok(())
}

/// Recomputes every stored folded name with the current Unicode pipeline
/// (NFC composition + lowercase). Schema v1 was built with lowercase only, so
/// macOS NFD names and decomposed Latin input could disagree with queries.
fn normalize_folded_names(connection: &mut Connection) -> Result<()> {
    let rows = {
        let mut statement = connection.prepare("SELECT id, name, name_folded FROM files")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let transaction = connection.transaction()?;
    {
        let mut update = transaction.prepare("UPDATE files SET name_folded = ?1 WHERE id = ?2")?;
        for (id, name, current) in rows {
            let folded = fold(&name);
            // Most names are already canonical; updating them would needlessly
            // rewrite every FTS row and grow the WAL during upgrade.
            if folded != current {
                update.execute(rusqlite::params![folded, id])?;
            }
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Deletes legacy lossy placeholder rows (U+FFFD) whose stored path no longer
/// exists on disk. Older builds mapped non-UTF-8 names to `�`, which could
/// surface stale aliases or target a different real file during delete/rename.
/// Existing literal U+FFFD files and accessible roots are kept.
fn remove_lossy_aliases(connection: &mut Connection) -> Result<()> {
    const REPLACEMENT: &str = "\u{FFFD}";
    let files = {
        let mut statement = connection.prepare(
            "SELECT id, path FROM files
             WHERE instr(path, ?1) > 0 OR instr(name, ?1) > 0",
        )?;
        let rows = statement
            .query_map([REPLACEMENT], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let obsolete_files = files
        .into_iter()
        .filter(|(_, path)| std::fs::symlink_metadata(path).is_err())
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let roots = {
        let mut statement =
            connection.prepare("SELECT root FROM roots WHERE instr(root, ?1) > 0")?;
        let rows = statement
            .query_map([REPLACEMENT], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let obsolete_roots = roots
        .into_iter()
        .filter(|root| !std::path::Path::new(root).is_dir())
        .collect::<Vec<_>>();
    if obsolete_files.is_empty() && obsolete_roots.is_empty() {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    {
        let mut delete_file = transaction.prepare("DELETE FROM files WHERE id = ?1")?;
        for id in obsolete_files {
            delete_file.execute([id])?;
        }
    }
    for root in obsolete_roots {
        transaction.execute("DELETE FROM files WHERE root = ?1", [&root])?;
        transaction.execute("DELETE FROM roots WHERE root = ?1", [&root])?;
    }
    transaction.commit()?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn version_of(connection: &Connection) -> i64 {
        connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn open_stamps_and_reuses_the_schema_version() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize(&mut connection).unwrap();
        assert_eq!(version_of(&connection), SCHEMA_VERSION);
        // Re-running must be a no-op rather than a rebuild.
        initialize(&mut connection).unwrap();
        assert_eq!(version_of(&connection), SCHEMA_VERSION);
    }

    #[test]
    fn rejects_a_newer_schema_version() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let error = initialize(&mut connection).unwrap_err().to_string();
        assert!(error.contains("newer than this FlashFind build"));
    }
}
