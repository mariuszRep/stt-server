//! `POST /v1/embeddings` through the real router. Every test but the last runs without a model
//! (the request checks, the role errors, the model lists). The last loads a real embedding model
//! and is ignored unless asked for: set `STT_TEST_EMBED_GGUF` to nomic-embed-text v1.5 (any
//! quantisation; the file is only read) and run `cargo test --test embeddings -- --ignored`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use stt_server::api::router;
use stt_server::app::{open_app_at, App};

const NOMIC: &str = "nomic-embed-text-v1.5";

struct Harness {
    app: Option<Arc<App>>,
    router: Option<Router>,
    token: String,
    dir: PathBuf,
}

impl Harness {
    /// A server in a temporary data directory; `installed` rows point at `path`.
    fn start(name: &str, installed: &[&str], path: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("stt-embed-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = open_app_at(dir.clone()).unwrap();
        {
            let db = app.db.lock().unwrap();
            for id in installed {
                db.execute(
                    "INSERT INTO installed(id,path,sha256,source) VALUES(?1,?2,'x','catalog_download')",
                    rusqlite::params![id, path],
                )
                .unwrap();
            }
        }
        Self {
            token: app.token.clone(),
            router: Some(router(app.clone())),
            app: Some(app),
            dir,
        }
    }

    fn app(&self) -> &Arc<App> {
        self.app.as_ref().unwrap()
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.router.clone().unwrap().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {}", self.token))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.send(
            Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {}", self.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.router.take();
        self.app.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A short silent 16 kHz mono WAV.
fn silent_wav() -> Vec<u8> {
    let samples = 1600u32;
    let data = samples * 2;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(16_000u32.to_le_bytes());
    wav.extend(32_000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    wav.extend(vec![0u8; data as usize]);
    wav
}

#[tokio::test]
async fn the_catalog_offers_nomic_embed_text_as_an_embedding_model() {
    let harness = Harness::start("catalog", &[], "unused");
    let model = harness
        .app()
        .catalog
        .iter()
        .find(|model| model.slug == NOMIC)
        .expect("nomic-embed-text is in the catalog");
    assert_eq!(model.role.as_str(), "embeddings");
    assert_eq!(model.role.model_type(), "embedding");
    assert_eq!(model.files.len(), 1);
    let file = &model.files[0];
    assert_eq!(file.filename, "nomic-embed-text-v1.5.Q8_0.gguf");
    assert_eq!(file.sha256.len(), 64);
    assert_eq!(
        model.matryoshka_dimensions.as_deref(),
        Some(&[768, 512, 256, 128, 64][..])
    );

    // Not downloaded: listed in the manager with its role, absent from the callable list.
    let (status, manage) = harness.get("/models/manage").await;
    assert_eq!(status, StatusCode::OK);
    let row = manage["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == NOMIC)
        .expect("listed")
        .clone();
    assert_eq!(row["type"], "embedding");
    assert_eq!(row["roles"], json!(["embeddings"]));
    assert_eq!(row["kind"], "embedding");
    assert_eq!(row["downloaded"], false);
    assert_eq!(
        row["effective_capabilities"]["dimensions"]["status"],
        "supported"
    );
    let (_, models) = harness.get("/v1/models").await;
    assert!(models["data"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["id"] != NOMIC));
}

#[tokio::test]
async fn an_installed_embedding_model_is_listed_with_its_role() {
    let harness = Harness::start("listed", &[NOMIC], "unused");
    let (status, models) = harness.get("/v1/models").await;
    assert_eq!(status, StatusCode::OK);
    let entry = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == NOMIC)
        .expect("listed")
        .clone();
    assert_eq!(entry["type"], "embedding");
    assert_eq!(entry["roles"], json!(["embeddings"]));
    assert_eq!(entry["ref"], format!("embedding/stt-server/{NOMIC}"));
    assert_eq!(
        entry["capabilities"]["encoding_format"]["status"],
        "supported"
    );

    let (status, registry) = harness.get("/v1/registry").await;
    assert_eq!(status, StatusCode::OK);
    let text = registry.to_string();
    assert!(
        text.contains(&format!("embedding/stt-server/{NOMIC}")),
        "{text}"
    );
    assert!(text.contains("text-embedding"));
}

#[tokio::test]
async fn each_endpoint_refuses_the_wrong_kind_of_model() {
    let harness = Harness::start("roles", &[], "unused");
    let speech = harness.app().catalog[0].slug.clone();
    {
        let db = harness.app().db.lock().unwrap();
        for id in [speech.as_str(), NOMIC, "qwen3-0.6b"] {
            db.execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
                rusqlite::params![id],
            )
            .unwrap();
        }
    }
    // Embeddings refuses a speech model and a language model.
    for id in [speech.as_str(), "qwen3-0.6b"] {
        let (status, error) = harness
            .post("/v1/embeddings", json!({"model": id, "input": "hello"}))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}");
        assert_eq!(error["error"]["code"], "model_not_embedding");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["param"], "model");
    }
    // Chat refuses an embedding model.
    let (status, error) = harness
        .post(
            "/v1/chat/completions",
            json!({"model": NOMIC, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "model_not_language");
    // Transcription refuses an embedding model, and so does making it the dictation model.
    let boundary = "embedtestboundary";
    let mut body = Vec::new();
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{NOMIC}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(silent_wav());
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    let (status, error) = harness
        .send(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/transcriptions")
                .header("authorization", format!("Bearer {}", harness.token))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["error"]["code"], "model_not_speech");
    let (status, error) = harness
        .post(&format!("/models/manage/{NOMIC}/default"), json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["error"]["code"], "model_not_speech");
    // Unknown model: 404.
    let (status, error) = harness
        .post("/v1/embeddings", json!({"model": "nope", "input": "x"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["error"]["code"], "model_not_found");
    // Nothing was loaded by any of this.
    assert!(harness.app().embedding.lock().unwrap().is_none());
    assert!(harness.app().language.lock().unwrap().is_none());
}

#[tokio::test]
async fn bad_requests_are_refused_before_anything_loads() {
    let harness = Harness::start("bad", &[NOMIC], "unused");
    for (body, code, param) in [
        (
            json!({"model": NOMIC}),
            "missing_required_parameter",
            "input",
        ),
        (
            json!({"model": NOMIC, "input": [1, 2]}),
            "unsupported_input",
            "input",
        ),
        (
            json!({"model": NOMIC, "input": "x", "encoding_format": "int8"}),
            "invalid_value",
            "encoding_format",
        ),
        (
            json!({"model": NOMIC, "input": "x", "dimensions": 1024}),
            "invalid_value",
            "dimensions",
        ),
        (
            json!({"model": NOMIC, "input": "x", "keep_alive": "soon"}),
            "invalid_keep_alive",
            "keep_alive",
        ),
    ] {
        let (status, error) = harness.post("/v1/embeddings", body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(error["error"]["code"], code, "{body}");
        assert_eq!(error["error"]["param"], param, "{body}");
    }
    assert!(harness.app().embedding.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_model_file_that_cannot_load_is_a_clear_error() {
    let dir = std::env::temp_dir().join(format!("stt-embed-notgguf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("not.gguf");
    std::fs::write(&file, b"this is not a model").unwrap();
    let harness = Harness::start("notgguf", &[NOMIC], &file.to_string_lossy());
    let (status, error) = harness
        .post("/v1/embeddings", json!({"model": NOMIC, "input": "hello"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["error"]["code"], "model_load_failed");
    assert!(harness.app().embedding.lock().unwrap().is_none());
    drop(harness);
    let _ = std::fs::remove_dir_all(&dir);
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn vectors(body: &Value) -> Vec<Vec<f32>> {
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| serde_json::from_value(entry["embedding"].clone()).unwrap())
        .collect()
}

/// With the real model: one vector per input, in order, unit length, 768 long (or `dimensions`);
/// sentences that mean the same score clearly higher than ones that do not; the model shows in
/// the loaded list as the embeddings role, not pinned, and `keep_alive: 0` unloads it.
#[tokio::test]
#[ignore = "needs STT_TEST_EMBED_GGUF (nomic-embed-text v1.5)"]
async fn the_real_model_embeds_meaning() {
    let path = std::env::var("STT_TEST_EMBED_GGUF").expect("STT_TEST_EMBED_GGUF names the model");
    assert!(std::path::Path::new(&path).is_file(), "{path}");
    let harness = Harness::start("real", &[NOMIC], &path);
    if let Ok(backend) = std::env::var("STT_TEST_LLM_BACKEND") {
        let db = harness.app().db.lock().unwrap();
        db.execute(
            "INSERT INTO settings(key,value) VALUES('preferred_backend',?1)",
            rusqlite::params![backend],
        )
        .unwrap();
    }
    let (status, one) = harness
        .post(
            "/v1/embeddings",
            json!({"model": NOMIC, "input": "search_query: How do I bake bread?"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    let single = vectors(&one);
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].len(), 768);
    assert!((cosine(&single[0], &single[0]) - 1.0).abs() < 1e-3);
    assert!(one["usage"]["prompt_tokens"].as_u64().unwrap() > 0);

    let inputs = [
        "search_document: The cat sat on the mat.",
        "search_document: A kitten was sitting on the rug.",
        "search_document: Quarterly revenue rose by twelve percent.",
        "search_query: How do I bake bread?",
    ];
    let (status, many) = harness
        .post(
            "/v1/embeddings",
            json!({"model": NOMIC, "input": inputs, "keep_alive": "10m"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{many}");
    let list = vectors(&many);
    assert_eq!(list.len(), 4);
    for (index, entry) in many["data"].as_array().unwrap().iter().enumerate() {
        assert_eq!(entry["index"], index);
    }
    // In order: the last input is the single query from before.
    assert!(cosine(&list[3], &single[0]) > 0.99);
    let same = cosine(&list[0], &list[1]);
    let different = cosine(&list[0], &list[2]);
    eprintln!("same meaning {same:.3}, different {different:.3}");
    assert!(same > different + 0.1, "{same} vs {different}");

    let (status, short) = harness
        .post(
            "/v1/embeddings",
            json!({"model": NOMIC, "input": inputs[0], "dimensions": 256, "encoding_format": "base64"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{short}");
    assert_eq!(
        short["data"][0]["embedding"].as_str().unwrap().len(),
        (256 * 4usize).div_ceil(3) * 4
    );

    let (_, loaded) = harness.get("/models/manage/loaded").await;
    let row = loaded["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == NOMIC)
        .expect("loaded")
        .clone();
    assert_eq!(row["kind"], "embedding");
    assert_eq!(row["pinned"], false);
    assert_eq!(row["keep_alive"], "600s");

    let (status, unloaded) = harness
        .post(
            &format!("/models/manage/{NOMIC}/load"),
            json!({"keep_alive": 0}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{unloaded}");
    assert_eq!(unloaded["unloaded"], true);
    assert!(harness.app().embedding.lock().unwrap().is_none());
}
