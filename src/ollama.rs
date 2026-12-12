//! The language models Ollama has already downloaded, used where they are.
//!
//! Ollama keeps each model as a manifest (`manifests/<host>/<namespace>/<model>/<tag>`, JSON) that
//! names its files by digest, and the files themselves as `blobs/sha256-<digest>`. The file of a
//! chat model is an ordinary GGUF, so llama.cpp runs it in place: no second download. Ollama does
//! not need to be running.
//!
//! The folder belongs to Ollama: this server only reads it. It never writes, moves or deletes
//! anything there, and removing such a model is refused (see `api::remove_model`).
//!
//! Nothing here happens unless the models folder is Ollama's (`--models-dir ollama`, or
//! `user_models_dir` in `PATCH /v1/local/config`). [`sync_models_dir`] then runs at startup, when
//! the setting changes and on every `POST /models/manage/refresh`. A file that was already
//! checked by this server version is not opened again. A new one is checked by llama.cpp without
//! loading its weights; one that cannot run stays in the list with the reason and is never offered.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::params;
use serde_json::{json, Value};

use crate::app::App;
use crate::gguf_probe::probe_gguf_file;
use crate::llama_chat::MAX_CONTEXT;
use crate::store::{all_installed, installed_file, InstalledFile, SOURCE_OLLAMA};
use crate::verify::file_mtime_ms;

const MODEL_LAYER: &str = "application/vnd.ollama.image.model";
const ADAPTER_LAYER: &str = "application/vnd.ollama.image.adapter";
const DEFAULT_HOST: &str = "registry.ollama.ai";
const DEFAULT_NAMESPACE: &str = "library";
/// A manifest is a page of JSON; anything larger is not one.
const MAX_JSON_BYTES: u64 = 1024 * 1024;

/// What a [`sync`] changed, in the shape of a refresh operation's result lists.
#[derive(Debug, Default)]
pub struct Synced {
    pub registered: Vec<Value>,
    pub unsupported: Vec<Value>,
    pub removed: Vec<Value>,
}

/// One model as its manifest describes it.
#[derive(Debug, PartialEq)]
struct Tagged {
    /// Ollama's own name for it, tag included: `qwen3:4b-instruct`.
    id: String,
    sha256: String,
    size: u64,
    blob: PathBuf,
    quant: Option<String>,
    adapter: bool,
}

/// Ollama's model folder on this computer: `OLLAMA_MODELS` or its default folder, whichever has
/// models. `OLLAMA_MODELS` can name an empty folder while the models are still in the default one.
pub fn find() -> Option<PathBuf> {
    let configured = std::env::var_os("OLLAMA_MODELS").map(PathBuf::from);
    let default = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".ollama").join("models"));
    configured
        .into_iter()
        .chain(default)
        .find(|folder| folder.is_absolute() && is_store(folder))
}

/// Whether `folder` is laid out the way Ollama keeps its models and has at least one.
pub fn is_store(folder: &Path) -> bool {
    models_in(folder).is_ok_and(|models| !models.is_empty())
}

fn read_json(path: &Path) -> Option<Value> {
    if std::fs::metadata(path).ok()?.len() > MAX_JSON_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The blob file a digest names, and the bare hash. Only a plain SHA-256 digest is accepted, so a
/// manifest can never point outside the blobs folder.
fn blob(folder: &Path, digest: &str) -> Option<(PathBuf, String)> {
    let hash = digest.strip_prefix("sha256:")?;
    (hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| {
        (
            folder.join("blobs").join(format!("sha256-{hash}")),
            hash.to_ascii_lowercase(),
        )
    })
}

/// The name Ollama shows: the host and namespace are left out when they are its own library's.
fn tag_name(host: &str, namespace: &str, model: &str, tag: &str) -> String {
    match (host, namespace) {
        (DEFAULT_HOST, DEFAULT_NAMESPACE) => format!("{model}:{tag}"),
        (DEFAULT_HOST, _) => format!("{namespace}/{model}:{tag}"),
        _ => format!("{host}/{namespace}/{model}:{tag}"),
    }
}

/// A model without a GGUF file of its own (a cloud model) has no model layer and is left out.
fn read_manifest(folder: &Path, path: &Path, id: String) -> Option<Tagged> {
    let manifest = read_json(path)?;
    let layers = manifest["layers"].as_array()?;
    let of_type = |kind: &str| layers.iter().find(|layer| layer["mediaType"] == kind);
    let model = of_type(MODEL_LAYER)?;
    let (file, sha256) = blob(folder, model["digest"].as_str()?)?;
    let quant = manifest["config"]["digest"]
        .as_str()
        .and_then(|digest| blob(folder, digest))
        .and_then(|(config, _)| read_json(&config))
        .and_then(|config| config["file_type"].as_str().map(str::to_owned));
    Some(Tagged {
        id,
        sha256,
        size: model["size"].as_u64()?,
        blob: file,
        quant,
        adapter: of_type(ADAPTER_LAYER).is_some(),
    })
}

/// The entries of a folder by name; a folder that does not exist has none.
fn entries(path: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let listing = match std::fs::read_dir(path) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in listing {
        let entry = entry?;
        found.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
        ));
    }
    found.sort();
    Ok(found)
}

/// Every model whose manifest and file are in `folder`.
fn models_in(folder: &Path) -> std::io::Result<Vec<Tagged>> {
    let mut models = Vec::new();
    let directories = |path: &Path| {
        entries(path).map(|found| found.into_iter().filter(|(_, path)| path.is_dir()))
    };
    for (host, path) in directories(&folder.join("manifests"))? {
        for (namespace, path) in directories(&path)? {
            for (model, path) in directories(&path)? {
                for (tag, path) in entries(&path)? {
                    let id = tag_name(&host, &namespace, &model, &tag);
                    models.extend(read_manifest(folder, &path, id));
                }
            }
        }
    }
    Ok(models)
}

/// Whether a registered row still describes this file and was checked by this server version: a
/// newer llama.cpp may run what an older one could not.
fn is_current(row: &InstalledFile, tagged: &Tagged, mtime: i64) -> bool {
    row.source == SOURCE_OLLAMA
        && row.path == tagged.blob
        && row.sha256 == tagged.sha256
        && row.mtime_ms == Some(mtime)
        && !row.needs_verification
        && row
            .custom_claims
            .as_ref()
            .is_some_and(|claims| claims["checked_by"] == env!("CARGO_PKG_VERSION"))
}

/// [`sync`] with the models folder in effect. Another kind of folder has no Ollama models, so any
/// listed before are dropped from the list.
pub fn sync_models_dir(app: &App) -> Result<Synced, String> {
    let folder = crate::store::models_dir(app)
        .map_err(|error| error.message)?
        .filter(|folder| folder.join("manifests").exists());
    sync(app, folder.as_deref())
}

/// Brings the registered Ollama models in line with `folder`. Blocking: reads files.
pub fn sync(app: &App, folder: Option<&Path>) -> Result<Synced, String> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut synced = Synced::default();
    let mut present = HashSet::new();
    let models = match folder.map(models_in).transpose() {
        Ok(models) => models.unwrap_or_default(),
        // Unreadable for now: keep what is listed.
        Err(error) => {
            synced.unsupported.push(json!({
                "path": folder.unwrap_or(Path::new("")).to_string_lossy(),
                "reason": error.to_string(),
                "retryable": true,
            }));
            return Ok(synced);
        }
    };
    for tagged in models {
        // The size is checked so a file Ollama is still downloading is not taken for a model.
        let whole = std::fs::metadata(&tagged.blob).is_ok_and(|file| file.len() == tagged.size);
        let Some(mtime) = file_mtime_ms(&tagged.blob).ok().filter(|_| whole) else {
            continue;
        };
        present.insert(tagged.id.clone());
        let known = installed_file(app, &tagged.id).map_err(|error| error.message)?;
        if !known.is_some_and(|row| is_current(&row, &tagged, mtime)) {
            register(app, &tagged, mtime, &mut synced)?;
        }
    }
    for row in all_installed(app).map_err(|error| error.message)? {
        if row.source == SOURCE_OLLAMA && !present.contains(&row.id) {
            app.db
                .lock()
                .map_err(|error| error.to_string())?
                .execute("DELETE FROM installed WHERE id=?1", params![row.id])
                .map_err(|error| error.to_string())?;
            synced
                .removed
                .push(json!({"id": row.id, "path": row.path.to_string_lossy()}));
        }
    }
    Ok(synced)
}

fn register(app: &App, tagged: &Tagged, mtime: i64, synced: &mut Synced) -> Result<(), String> {
    let probe = probe_gguf_file(&tagged.blob);
    let checked = if tagged.adapter {
        Err("it is an adapter on top of another model".to_owned())
    } else {
        probe
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|_| crate::llama_engine::check_chat_model(&tagged.blob))
    };
    let path = tagged.blob.to_string_lossy().into_owned();
    let mut claims = json!({"checked_by": env!("CARGO_PKG_VERSION")});
    match &checked {
        Ok(trained) => {
            claims["context_length"] = json!((*trained).min(MAX_CONTEXT));
            synced
                .registered
                .push(json!({"id": tagged.id, "quant": tagged.quant, "source": SOURCE_OLLAMA, "path": path}));
        }
        Err(reason) => {
            claims["unsupported"] = json!(reason);
            synced
                .unsupported
                .push(json!({"id": tagged.id, "path": path, "reason": reason}));
        }
    }
    let (name, architecture) = match probe {
        Ok(probe) => (probe.display_name, probe.architecture),
        Err(_) => (None, "unknown".to_owned()),
    };
    app.db
        .lock()
        .map_err(|error| error.to_string())?
        .execute(
            "INSERT OR REPLACE INTO installed(id,path,sha256,quant,filename,size_bytes,source,custom_name,custom_arch,custom_claims,mtime_ms,needs_verification)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0)",
            params![
                tagged.id,
                path,
                tagged.sha256,
                tagged.quant,
                tagged.blob.file_name().map(|name| name.to_string_lossy()),
                tagged.size as i64,
                SOURCE_OLLAMA,
                name.as_deref().unwrap_or(&tagged.id),
                architecture,
                claims.to_string(),
                mtime,
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::open_app_at;
    use std::sync::Arc;

    pub struct Fixture {
        pub app: Arc<App>,
        pub folder: PathBuf,
        dir: PathBuf,
    }

    impl Fixture {
        pub fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("stt-ollama-{}", uuid::Uuid::new_v4()));
            Self {
                app: open_app_at(dir.join("data")).unwrap(),
                folder: dir.join("ollama"),
                dir,
            }
        }

        /// Writes a model the way Ollama stores it and returns its blob.
        pub fn add(&self, name: &str, hash: char, contents: &[u8]) -> PathBuf {
            let digest = |c: char| format!("sha256:{}", c.to_string().repeat(64));
            let blobs = self.folder.join("blobs");
            std::fs::create_dir_all(&blobs).unwrap();
            let file = blobs.join(digest(hash).replace(':', "-"));
            std::fs::write(&file, contents).unwrap();
            std::fs::write(
                blobs.join(digest('c').replace(':', "-")),
                r#"{"file_type":"Q4_K_M"}"#,
            )
            .unwrap();
            let manifest = self.folder.join("manifests").join(name);
            std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            let body = json!({
                "config": {"digest": digest('c')},
                "layers": [{"mediaType": MODEL_LAYER, "digest": digest(hash), "size": contents.len()}],
            });
            std::fs::write(manifest, body.to_string()).unwrap();
            file
        }

        pub fn sync(&self) -> Synced {
            sync(&self.app, Some(&self.folder)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn names_are_the_ones_ollama_shows() {
        assert_eq!(
            tag_name(DEFAULT_HOST, "library", "qwen3", "4b-instruct"),
            "qwen3:4b-instruct"
        );
        assert_eq!(tag_name(DEFAULT_HOST, "ann", "m", "latest"), "ann/m:latest");
        assert_eq!(tag_name("hf.co", "a", "b", "Q4"), "hf.co/a/b:Q4");
    }

    #[test]
    fn a_manifest_cannot_point_outside_the_blobs_folder() {
        let folder = Path::new("models");
        for digest in ["sha256:../../secret", "md5:00", "sha256:", "x"] {
            assert!(blob(folder, digest).is_none(), "{digest}");
        }
        assert!(blob(folder, &format!("sha256:{}", "a".repeat(64))).is_some());
    }

    #[test]
    fn a_file_that_cannot_run_is_listed_with_the_reason_and_left_alone() {
        let fixture = Fixture::new();
        let file = fixture.add(
            "registry.ollama.ai/library/broken/latest",
            'a',
            b"not a model",
        );
        let synced = fixture.sync();
        assert!(synced.registered.is_empty());
        assert_eq!(synced.unsupported.len(), 1);
        let row = installed_file(&fixture.app, "broken:latest")
            .unwrap()
            .unwrap();
        assert!(row.unsupported_reason().is_some());
        assert_eq!(row.quant.as_deref(), Some("Q4_K_M"));
        assert_eq!(std::fs::read(&file).unwrap(), b"not a model");
        // Checked once: the same file is not opened again.
        assert!(fixture.sync().unsupported.is_empty());
    }

    #[test]
    fn an_unfinished_download_is_not_a_model() {
        let fixture = Fixture::new();
        let file = fixture.add("registry.ollama.ai/library/m/latest", 'a', b"whole file");
        std::fs::write(file, b"half").unwrap();
        assert!(fixture.sync().unsupported.is_empty());
        assert!(all_installed(&fixture.app).unwrap().is_empty());
    }

    #[test]
    fn a_model_removed_in_ollama_leaves_the_list_but_an_unreadable_folder_does_not() {
        let fixture = Fixture::new();
        fixture.add("registry.ollama.ai/library/m/latest", 'a', b"x");
        fixture.sync();
        let manifests = fixture.folder.join("manifests");
        let aside = fixture.folder.join("aside");
        std::fs::rename(&manifests, &aside).unwrap();
        std::fs::write(&manifests, b"a file, not a folder").unwrap();
        fixture.sync();
        assert_eq!(all_installed(&fixture.app).unwrap().len(), 1);
        std::fs::remove_file(&manifests).unwrap();
        assert_eq!(fixture.sync().removed.len(), 1);
        assert!(all_installed(&fixture.app).unwrap().is_empty());
    }

    #[test]
    fn pointing_the_models_folder_elsewhere_drops_ollamas_models() {
        let fixture = Fixture::new();
        fixture.add("registry.ollama.ai/library/m/latest", 'a', b"x");
        assert!(is_store(&fixture.folder));
        fixture.sync();
        assert_eq!(sync(&fixture.app, None).unwrap().removed.len(), 1);
    }

    #[test]
    fn a_restart_keeps_the_row_ready() {
        let fixture = Fixture::new();
        fixture.add("registry.ollama.ai/library/m/latest", 'a', b"x");
        fixture.sync();
        let again = open_app_at(fixture.app.data_dir.clone()).unwrap();
        let row = installed_file(&again, "m:latest").unwrap().unwrap();
        assert!(!row.needs_verification);
    }
}
