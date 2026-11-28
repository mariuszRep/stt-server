//! Measures Parakeet word boosting on a set of clips.
//!
//! `cargo run --release --example boost_eval -- MODEL.gguf MANIFEST.json OUT.json [WEIGHTS] [--cpu] [--repeats=N]`
//!
//! The manifest is `{"clips": [{"id": "...", "wav": "path", "boost": ["word", ...]}]}`. Every clip
//! runs plainly and once per weight (`WEIGHTS`, comma separated, default `1,2,3`), `N` times each
//! (default 3; the plain and boosted runs take turns, so a busy machine slows both alike); the
//! output keeps each text and the fastest decode time. The clips and the output hold whatever
//! was said in them: keep both out of the repository.

use std::{env, error::Error, fs, path::Path};

use serde_json::{json, Value};
use stt_server::{audio::decode_wav, engine::load_engine};
use transcribe_cpp::{ParakeetBoostOptions, RunExtension, RunOptions};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let cpu = args.iter().any(|arg| arg == "--cpu");
    let repeats: usize = match args.iter().find_map(|arg| arg.strip_prefix("--repeats=")) {
        Some(repeats) => repeats.parse::<usize>()?.max(1),
        None => 3,
    };
    let args: Vec<&String> = args.iter().filter(|arg| !arg.starts_with("--")).collect();
    if !(3..=4).contains(&args.len()) {
        return Err(
            "usage: boost_eval MODEL.gguf MANIFEST.json OUT.json [WEIGHTS] [--cpu] [--repeats=N]"
                .into(),
        );
    }
    let weights: Vec<f32> = args
        .get(3)
        .map_or("1,2,3", |weights| weights.as_str())
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;

    let manifest: Value = serde_json::from_slice(&fs::read(args[1])?)?;
    let clips = manifest["clips"]
        .as_array()
        .ok_or("manifest has no clips")?;
    let (model, diagnostic) = load_engine(Path::new(args[0]), if cpu { "cpu" } else { "auto" })?;
    eprintln!(
        "backend={} arch={} variant={}",
        diagnostic.observed_backend,
        model.arch(),
        model.variant()
    );
    let mut session = model.session()?;

    let mut rows = Vec::with_capacity(clips.len());
    for clip in clips {
        let wav = clip["wav"].as_str().ok_or("clip has no wav")?;
        let pcm =
            decode_wav(&fs::read(wav)?).map_err(|error| format!("{wav}: {}", error.message))?;
        let words: Vec<String> = clip["boost"]
            .as_array()
            .map(|words| {
                words
                    .iter()
                    .filter_map(|word| word.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        // One set of options per column: the plain decode first, then each weight.
        let mut columns = vec![RunOptions::default()];
        for &weight in &weights {
            columns.push(RunOptions {
                family: Some(RunExtension::ParakeetBoost(ParakeetBoostOptions {
                    words: words.clone(),
                    weight,
                })),
                ..Default::default()
            });
        }
        // One run to warm the session before anything is timed.
        session.run(&pcm, &columns[0])?;
        let mut texts = vec![String::new(); columns.len()];
        let mut fastest = vec![f32::INFINITY; columns.len()];
        for _ in 0..repeats {
            for (column, options) in columns.iter().enumerate() {
                let result = session.run(&pcm, options)?;
                fastest[column] = fastest[column].min(result.timings.decode_ms);
                texts[column] = result.text;
            }
        }
        let boosted: Vec<Value> = weights
            .iter()
            .enumerate()
            .map(|(i, weight)| {
                json!({ "weight": weight, "text": texts[i + 1], "decode_ms": fastest[i + 1] })
            })
            .collect();
        let (base_text, base_ms) = (&texts[0], fastest[0]);
        rows.push(json!({
            "id": clip["id"],
            "seconds": pcm.len() as f32 / 16_000.0,
            "base": { "text": base_text, "decode_ms": base_ms },
            "boost": boosted,
        }));
    }
    fs::write(
        args[2],
        serde_json::to_vec_pretty(&json!({ "weights": weights, "clips": rows }))?,
    )?;
    eprintln!("{} clips", rows.len());
    Ok(())
}
