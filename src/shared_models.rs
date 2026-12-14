//! Moves the models this server downloaded or imported before 0.3.9, which sit in
//! `<data dir>\models` named by their SHA-256, into the shared models folder with plain readable
//! names (goal `shared-models-folder`). The owner's models must never be lost:
//!
//! - the state database is copied once (`state.db.before-shared-models-folder.bak`) before the
//!   first file moves;
//! - each move is written to a journal (`models-move.json`) first, so a move cut short by a crash
//!   or power loss is finished or undone on the next start;
//! - on one drive a file is renamed (atomic); across drives it is copied, the copy's SHA-256 is
//!   checked against the recorded one, and only then is the original removed;
//! - a file that cannot be moved stays where it is, still registered and usable.
//!
//! Files dropped in by a person (`user_folder`) and Ollama's are never moved.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::store::{readable_destination, SOURCE_OLLAMA, SOURCE_USER_FOLDER};

const JOURNAL: &str = "models-move.json";
const BACKUP: &str = "state.db.before-shared-models-folder.bak";

#[derive(Serialize, Deserialize)]
struct Move {
    id: String,
    from: PathBuf,
    to: PathBuf,
    sha256: String,
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a == b
}

fn part_of(to: &Path) -> PathBuf {
    let mut name = to.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    to.with_file_name(name)
}

fn is_hash_name(path: &Path, sha256: &str) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(sha256))
}

fn write_journal(data_dir: &Path, entry: &Move) -> std::io::Result<()> {
    let path = data_dir.join(JOURNAL);
    let staged = data_dir.join(format!("{JOURNAL}.tmp"));
    fs::write(&staged, serde_json::to_vec(entry)?)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&staged)?
        .sync_all()?;
    fs::rename(staged, path)
}

fn set_path(db: &Connection, id: &str, path: &Path) -> rusqlite::Result<()> {
    let mtime = crate::verify::file_mtime_ms(path).ok();
    db.execute(
        "UPDATE installed SET path=?2, mtime_ms=COALESCE(?3, mtime_ms) WHERE id=?1",
        params![id, path.to_string_lossy().as_ref(), mtime],
    )?;
    Ok(())
}

fn hash_matches(path: &Path, sha256: &str) -> bool {
    crate::verify::sha256_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(sha256))
}

/// Finishes or undoes a move a previous start did not complete. Never removes the only copy.
fn recover(db: &Connection, data_dir: &Path) -> Result<(), Box<dyn Error>> {
    let journal = data_dir.join(JOURNAL);
    let Ok(bytes) = fs::read(&journal) else {
        return Ok(());
    };
    let Ok(entry) = serde_json::from_slice::<Move>(&bytes) else {
        eprintln!("warning: unreadable {JOURNAL} left in place; no model file was touched");
        return Ok(());
    };
    let from_exists = entry.from.is_file();
    let to_exists = entry.to.is_file();
    if to_exists && !from_exists {
        // The rename (or copy) finished; only the database update was lost.
        set_path(db, &entry.id, &entry.to)?;
    } else if to_exists && from_exists {
        // A copy across drives finished but the original was not removed yet.
        if hash_matches(&entry.to, &entry.sha256) {
            set_path(db, &entry.id, &entry.to)?;
            fs::remove_file(&entry.from)?;
        } else {
            // `to` did not exist when the move began, so this incomplete copy is ours.
            fs::remove_file(&entry.to)?;
        }
    }
    let _ = fs::remove_file(part_of(&entry.to));
    fs::remove_file(journal)?;
    Ok(())
}

fn move_one(db: &Connection, data_dir: &Path, entry: &Move) -> Result<(), Box<dyn Error>> {
    write_journal(data_dir, entry)?;
    if fs::rename(&entry.from, &entry.to).is_err() {
        // Another drive: copy, check the copy, then remove the original.
        let part = part_of(&entry.to);
        fs::copy(&entry.from, &part)?;
        fs::OpenOptions::new().write(true).open(&part)?.sync_all()?;
        if !hash_matches(&part, &entry.sha256) {
            let _ = fs::remove_file(&part);
            fs::remove_file(data_dir.join(JOURNAL))?;
            return Err("the copy does not match the recorded SHA-256".into());
        }
        fs::rename(&part, &entry.to)?;
        set_path(db, &entry.id, &entry.to)?;
        fs::remove_file(&entry.from)?;
    } else {
        set_path(db, &entry.id, &entry.to)?;
    }
    fs::remove_file(data_dir.join(JOURNAL))?;
    Ok(())
}

/// Moves every model this server placed in `<data dir>\models` under its hash into `target`
/// with a readable name. Logs and skips what it cannot move.
pub fn move_legacy_downloads(
    db: &Connection,
    data_dir: &Path,
    target: &Path,
) -> Result<(), Box<dyn Error>> {
    recover(db, data_dir)?;
    let legacy = data_dir.join("models");
    let mut query = db.prepare(
        "SELECT id,path,sha256,filename FROM installed WHERE source NOT IN (?1,?2) AND needs_verification=0",
    )?;
    let rows = query
        .query_map(params![SOURCE_USER_FOLDER, SOURCE_OLLAMA], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(query);
    let mut backed_up = false;
    for (id, from, sha256, filename) in rows {
        let in_legacy = from
            .parent()
            .is_some_and(|parent| same_path(parent, &legacy));
        if !in_legacy || !from.is_file() {
            continue;
        }
        let already_there = same_path(&legacy, target) && !is_hash_name(&from, &sha256);
        if already_there {
            continue;
        }
        if !backed_up {
            let backup = data_dir.join(BACKUP);
            if !backup.exists() {
                db.execute("VACUUM INTO ?1", params![backup.to_string_lossy().as_ref()])?;
            }
            fs::create_dir_all(target)?;
            backed_up = true;
        }
        let name = filename.unwrap_or_else(|| format!("{id}.gguf"));
        let entry = Move {
            to: readable_destination(target, &name, &sha256),
            id: id.clone(),
            from,
            sha256,
        };
        match move_one(db, data_dir, &entry) {
            Ok(()) => eprintln!("moved model {id} to {}", entry.to.display()),
            Err(error) => eprintln!(
                "warning: model {id} stays at {}: {error}",
                entry.from.display()
            ),
        }
    }
    Ok(())
}

/// The shared folder downloads go into, before the `App` exists: `--models-dir`, else the stored
/// `user_models_dir`, else the default; never a folder another program manages.
pub fn target_folder(db: &Connection, data_dir: &Path, cli: Option<&Path>) -> PathBuf {
    let stored = db
        .query_row(
            "SELECT value FROM settings WHERE key=?1",
            params![crate::store::SETTING_USER_MODELS_DIR],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(PathBuf::from);
    cli.map(Path::to_path_buf)
        .or(stored)
        .filter(|dir| !crate::store::managed_by_another_program(dir))
        .unwrap_or_else(|| crate::app::default_user_models_dir(data_dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stt-shared-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("models")).unwrap();
        dir
    }

    fn db_with(rows: &[(&str, &Path, &str, &str, &str)]) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE installed(id TEXT PRIMARY KEY, path TEXT NOT NULL, sha256 TEXT NOT NULL,
               filename TEXT, source TEXT NOT NULL, mtime_ms INTEGER, needs_verification INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        for (id, path, sha, filename, source) in rows {
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source) VALUES(?1,?2,?3,?4,?5)",
                params![id, path.to_string_lossy().as_ref(), sha, filename, source],
            )
            .unwrap();
        }
        db
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn path_of(db: &Connection, id: &str) -> PathBuf {
        PathBuf::from(
            db.query_row("SELECT path FROM installed WHERE id=?1", [id], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        )
    }

    #[test]
    fn hash_named_downloads_move_with_readable_names_and_drop_ins_stay() {
        let data = temp_dir();
        let shared = data.join("shared");
        let a = b"model a".to_vec();
        let b = b"model b".to_vec();
        let a_path = data.join("models").join(format!("{}.gguf", sha(&a)));
        let b_path = data.join("models").join(format!("{}.gguf", sha(&b)));
        let dropped = data.join("models").join("mine.gguf");
        fs::write(&a_path, &a).unwrap();
        fs::write(&b_path, &b).unwrap();
        fs::write(&dropped, b"mine").unwrap();
        // Two catalog files with the same name must not overwrite each other.
        let db = db_with(&[
            ("a", &a_path, &sha(&a), "model-Q4.gguf", "catalog_download"),
            ("b", &b_path, &sha(&b), "model-Q4.gguf", "import"),
            ("mine", &dropped, &sha(b"mine"), "mine.gguf", "user_folder"),
        ]);
        move_legacy_downloads(&db, &data, &shared).unwrap();
        let a_new = path_of(&db, "a");
        let b_new = path_of(&db, "b");
        assert_eq!(a_new, shared.join("model-Q4.gguf"));
        assert_ne!(a_new, b_new);
        assert!(b_new.starts_with(&shared));
        assert_eq!(fs::read(&a_new).unwrap(), a);
        assert_eq!(fs::read(&b_new).unwrap(), b);
        assert!(!a_path.exists() && !b_path.exists());
        assert_eq!(path_of(&db, "mine"), dropped);
        assert!(dropped.exists());
        assert!(data.join(BACKUP).exists());
        assert!(!data.join(JOURNAL).exists());
        // Running again changes nothing.
        move_legacy_downloads(&db, &data, &shared).unwrap();
        assert_eq!(path_of(&db, "a"), a_new);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_move_cut_short_after_the_rename_is_finished_on_the_next_start() {
        let data = temp_dir();
        let shared = data.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let bytes = b"weights".to_vec();
        let from = data.join("models").join(format!("{}.gguf", sha(&bytes)));
        let to = shared.join("m.gguf");
        let db = db_with(&[("m", &from, &sha(&bytes), "m.gguf", "catalog_download")]);
        // Crash: journal written, file renamed, database not updated.
        write_journal(
            &data,
            &Move {
                id: "m".into(),
                from: from.clone(),
                to: to.clone(),
                sha256: sha(&bytes),
            },
        )
        .unwrap();
        fs::write(&to, &bytes).unwrap();
        move_legacy_downloads(&db, &data, &shared).unwrap();
        assert_eq!(path_of(&db, "m"), to);
        assert_eq!(fs::read(&to).unwrap(), bytes);
        assert!(!data.join(JOURNAL).exists());
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_copy_cut_short_keeps_the_original_and_retries() {
        let data = temp_dir();
        let shared = data.join("shared");
        fs::create_dir_all(&shared).unwrap();
        let bytes = b"weights".to_vec();
        let from = data.join("models").join(format!("{}.gguf", sha(&bytes)));
        fs::write(&from, &bytes).unwrap();
        let to = shared.join("m.gguf");
        let db = db_with(&[("m", &from, &sha(&bytes), "m.gguf", "catalog_download")]);
        // Crash mid-copy across drives: a truncated copy at `to`, original still there.
        write_journal(
            &data,
            &Move {
                id: "m".into(),
                from: from.clone(),
                to: to.clone(),
                sha256: sha(&bytes),
            },
        )
        .unwrap();
        fs::write(&to, b"wei").unwrap();
        move_legacy_downloads(&db, &data, &shared).unwrap();
        let now = path_of(&db, "m");
        assert!(now.starts_with(&shared));
        assert_eq!(fs::read(&now).unwrap(), bytes);
        assert!(!from.exists());
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_folder_another_program_manages_is_never_the_target() {
        let data = temp_dir();
        let ollama = data.join("ollama-models");
        fs::create_dir_all(ollama.join("manifests")).unwrap();
        fs::create_dir_all(ollama.join("blobs")).unwrap();
        let db = db_with(&[]);
        let target = target_folder(&db, &data, Some(&ollama));
        assert_ne!(target, ollama);
        fs::remove_dir_all(&data).unwrap();
    }
}
