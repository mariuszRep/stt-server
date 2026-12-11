//! llama.cpp and transcribe-cpp in one process, each behind `Engine`. Needs models, so it is
//! skipped unless `STT_TEST_LLM_GGUF` names a GGUF language model (`STT_TEST_LLM_BACKEND=cpu`
//! keeps llama.cpp off the GPU); with
//! `STT_TEST_PARAKEET_TRANSCRIBE` naming a transcribe-cpp speech model, a transcription of the
//! fixture clip runs first, which proves the two ggml copies coexist in the process.

use std::path::PathBuf;

use stt_server::engine::{Engine, EngineInput, TranscribeEngine};
use stt_server::llama_engine::LlamaEngine;

const SPEECH_WAV: &[u8] = include_bytes!("fixtures/speech-16k.wav");

fn model_from_env(variable: &str) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os(variable)?);
    assert!(path.is_file(), "{variable} is not a file: {path:?}");
    Some(path)
}

#[test]
fn llama_cpp_generates_after_transcribe_cpp_transcribes() {
    let Some(llm) = model_from_env("STT_TEST_LLM_GGUF") else {
        eprintln!("skipped: STT_TEST_LLM_GGUF is not set");
        return;
    };

    let mut transcriber = TranscribeEngine::default();
    match model_from_env("STT_TEST_PARAKEET_TRANSCRIBE") {
        Some(speech_model) => {
            let diagnostic = transcriber.load(&speech_model, "auto").unwrap();
            let pcm = stt_server::audio::decode_wav(SPEECH_WAV).unwrap();
            let text = transcriber.run(EngineInput::Audio(&pcm)).unwrap();
            eprintln!(
                "transcribe-cpp on {}: {text:?}",
                diagnostic.observed_backend
            );
            assert!(!text.trim().is_empty(), "transcription is empty");
        }
        None => eprintln!("transcription skipped: STT_TEST_PARAKEET_TRANSCRIBE is not set"),
    }

    let mut engine = LlamaEngine::default();
    assert!(engine.memory().is_none(), "nothing is loaded yet");
    let preference = std::env::var("STT_TEST_LLM_BACKEND").unwrap_or_else(|_| "auto".to_owned());
    let diagnostic = engine.load(&llm, &preference).unwrap();
    eprintln!(
        "llama.cpp backend: {} (fallback: {:?})",
        diagnostic.observed_backend, diagnostic.fallback_reason
    );
    eprintln!("llama.cpp memory: {:?}", engine.memory().unwrap());

    let text = engine
        .run(EngineInput::Prompt {
            text: "The capital of France is",
            max_tokens: 16,
        })
        .unwrap();
    eprintln!("llama.cpp generated: {text:?}");
    assert!(!text.trim().is_empty(), "generation is empty");

    assert!(engine.run(EngineInput::Audio(&[0.0; 160])).is_err());
    engine.unload();
    assert!(engine.memory().is_none());

    // Transcription still works after llama.cpp has run and unloaded.
    if transcriber.memory().is_some() {
        let pcm = stt_server::audio::decode_wav(SPEECH_WAV).unwrap();
        let text = transcriber.run(EngineInput::Audio(&pcm)).unwrap();
        assert!(
            !text.trim().is_empty(),
            "transcription after llama.cpp is empty"
        );
    }
}
