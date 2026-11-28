//! Pure response formatting for `/v1/audio/transcriptions` and
//! `/v1/audio/translations`. Fed from a plain struct (`DiagnosticsExtra`) plus
//! the engine's own `Transcript` and the `Plan` that produced the run, so it
//! is unit-testable without a loaded model.
//!
//! See `parity-design.md` "Responses" for the decided shape.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::errors::{ApiError, ApiResult};
use crate::run_plan::{Plan, ResponseFormat};
use crate::subtitles::{render_srt, render_vtt, Cue};

/// The Handy-style waterfall for how the reported language was decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageEvidence {
    TranslatedToEnglish,
    UserSelected,
    ModelConstrained,
    ModelDetected,
    Unknown,
}

impl LanguageEvidence {
    pub fn as_str(self) -> &'static str {
        match self {
            LanguageEvidence::TranslatedToEnglish => "translated_to_english",
            LanguageEvidence::UserSelected => "user_selected",
            LanguageEvidence::ModelConstrained => "model_constrained",
            LanguageEvidence::ModelDetected => "model_detected",
            LanguageEvidence::Unknown => "unknown",
        }
    }

    /// Decide the waterfall from what the plan decided and what the engine
    /// actually reported at run time. `plan_evidence` is `Plan::language_evidence_hint`
    /// (already accounts for `user_selected` / `model_constrained` /
    /// `translated_to_english`); `engine_detected` is whether
    /// `Transcript.language` came back populated (the model detected it at
    /// run time, with no hint driving the choice).
    pub fn resolve(plan_evidence: Option<&str>, engine_detected: bool) -> Self {
        match plan_evidence {
            Some("translated_to_english") => LanguageEvidence::TranslatedToEnglish,
            Some("user_selected") => LanguageEvidence::UserSelected,
            Some("model_constrained") => LanguageEvidence::ModelConstrained,
            _ if engine_detected => LanguageEvidence::ModelDetected,
            _ => LanguageEvidence::Unknown,
        }
    }
}

/// Everything about the run that isn't already on `Transcript`/`Plan`, fed in
/// by the handler.
#[derive(Debug, Clone)]
pub struct DiagnosticsExtra {
    pub queue_wait_ms: u64,
    pub inference_ms: u64,
    pub audio_ms: u64,
    pub model: String,
    pub backend: String,
    pub fallback_reason: Option<String>,
    pub mel_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub truncated: bool,
    pub prompt_applied: bool,
    /// How many `boost` words the decoder was given; the key is left out of
    /// `x_diagnostics` when there were none.
    pub boost_words: usize,
    /// `Some(applied)` when the request included a language hint at all
    /// (Bug 2); `None` when no hint was sent, so the key is omitted from
    /// `x_diagnostics` entirely rather than reported as a misleading
    /// `false`.
    pub language_hint_applied: Option<bool>,
    pub applied_language: Option<String>,
    pub language_evidence: LanguageEvidence,
    /// Bug 1: set when a defaulted `verbose_json` timestamp request was
    /// retried without timestamps because the engine rejected the model's
    /// own advertised granularity.
    pub timestamps_unavailable: bool,
    /// The language the transcript was translated into; `None` when the run
    /// was a plain transcription (no target requested, or the source already
    /// was the target), so the key is omitted from `x_diagnostics`.
    pub target_language: Option<String>,
}

fn diagnostics_json(extra: &DiagnosticsExtra) -> Value {
    let mut v = json!({
        "queue_wait_ms": extra.queue_wait_ms,
        "inference_ms": extra.inference_ms,
        "audio_ms": extra.audio_ms,
        "model": extra.model,
        "backend": extra.backend,
        "fallback_reason": extra.fallback_reason,
        "language_evidence": extra.language_evidence.as_str(),
        "prompt_applied": extra.prompt_applied,
        "engine_timings": {
            "mel_ms": extra.mel_ms,
            "encode_ms": extra.encode_ms,
            "decode_ms": extra.decode_ms,
        },
    });
    if let Some(applied) = extra.language_hint_applied {
        v["language_hint_applied"] = json!(applied);
    }
    if let Some(language) = &extra.applied_language {
        v["applied_language"] = json!(language);
    }
    if let Some(target) = &extra.target_language {
        v["target_language"] = json!(target);
    }
    if extra.truncated {
        v["truncated"] = json!(true);
    }
    if extra.boost_words > 0 {
        v["boost_words"] = json!(extra.boost_words);
    }
    if extra.timestamps_unavailable {
        v["timestamps_unavailable"] = json!(true);
    }
    v
}

/// A formatted response body, still content-type-agnostic (the caller wires
/// this to the right `Content-Type` / status).
#[derive(Debug, Clone, PartialEq)]
pub enum Formatted {
    Json(Value),
    PlainText(String),
}

/// The transcript's timed segments, as `verbose_json` and the subtitle formats report them.
///
/// Bug 2 root cause (verified against transcribe-cpp-sys 0.2.3's
/// vendored C++, `arch/gigaam/model.cpp` and `arch/medasr/model.cpp`
/// `run()`): those two families' `run()` ignores the requested
/// timestamp granularity entirely and always fills only
/// `transcript.tokens` (real per-token `t0_ms`/`t1_ms`, computed
/// from the decoder's frame index), never `transcript.segments`
/// or `.words`, unlike parakeet/whisper, which always populate
/// `segments`. Their catalog/engine-reported ceiling is
/// genuinely `TOKEN` (see `capabilities::EffectiveCaps::
/// max_timestamp_granularity`'s doc comment), so a
/// `verbose_json` request against them is not incapable, it was
/// just reading the wrong field on our side: `transcript.tokens`
/// held real timing data that `segments`/`words` being empty
/// made look like the model produced nothing. Synthesize one
/// honest segment spanning the decoded tokens rather than report
/// empty timing for a model that did produce it.
fn timed_segments(transcript: &transcribe_cpp::Transcript, plan: &Plan) -> Vec<Cue> {
    if !transcript.segments.is_empty() {
        transcript
            .segments
            .iter()
            .map(|seg| Cue {
                start_ms: seg.t0_ms,
                end_ms: seg.t1_ms,
                text: seg.text.clone(),
            })
            .collect()
    } else if plan.timestamps != crate::capabilities::TimestampGranularity::None
        && !transcript.tokens.is_empty()
    {
        vec![Cue {
            start_ms: transcript.tokens.first().unwrap().t0_ms,
            end_ms: transcript.tokens.last().unwrap().t1_ms,
            text: transcript.text.clone(),
        }]
    } else {
        Vec::new()
    }
}

/// An `srt`/`vtt` body from the transcript's timed segments. A transcript with text but no timing
/// cannot become subtitles honestly, so that is a 422 rather than an invented cue.
fn subtitle_body(
    transcript: &transcribe_cpp::Transcript,
    plan: &Plan,
    render: fn(&[Cue]) -> String,
) -> ApiResult<Formatted> {
    let cues = timed_segments(transcript, plan);
    if cues.is_empty() && !transcript.text.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_capability",
            "The model returned no segment timestamps for this audio, so subtitles cannot be built",
        ));
    }
    Ok(Formatted::PlainText(render(&cues)))
}

/// Format a finished (possibly truncated) transcript per the plan's
/// `response_format`. `samples` is the input PCM sample count, at the fixed
/// 16 kHz engine rate, used for `duration = samples / 16000`.
pub fn format_response(
    transcript: &transcribe_cpp::Transcript,
    plan: &Plan,
    samples: usize,
    extra: &DiagnosticsExtra,
) -> ApiResult<Formatted> {
    let diagnostics = diagnostics_json(extra);
    Ok(match plan.response_format {
        ResponseFormat::Json => Formatted::Json(json!({
            "text": transcript.text,
            "x_diagnostics": diagnostics,
        })),
        ResponseFormat::Text => Formatted::PlainText(transcript.text.clone()),
        ResponseFormat::VerboseJson => {
            let duration = samples as f64 / 16_000.0;
            let language = extra
                .applied_language
                .clone()
                .or_else(|| transcript.language.clone());

            let segments: Vec<Value> = timed_segments(transcript, plan)
                .into_iter()
                .enumerate()
                .map(|(id, cue)| {
                    json!({
                        "id": id,
                        "start": cue.start_ms as f64 / 1000.0,
                        "end": cue.end_ms as f64 / 1000.0,
                        "text": cue.text,
                    })
                })
                .collect();

            let mut body = json!({
                "task": match plan.task {
                    crate::run_plan::PlannedTask::Transcribe => "transcribe",
                    crate::run_plan::PlannedTask::Translate => "translate",
                },
                "duration": duration,
                "text": transcript.text,
                "segments": segments,
                "x_diagnostics": diagnostics,
            });
            if let Some(language) = language {
                body["language"] = json!(language);
            }
            if plan.timestamps == crate::capabilities::TimestampGranularity::Word {
                let words: Vec<Value> = if !transcript.words.is_empty() {
                    transcript
                        .words
                        .iter()
                        .map(|w| {
                            json!({
                                "word": w.text,
                                "start": w.t0_ms as f64 / 1000.0,
                                "end": w.t1_ms as f64 / 1000.0,
                            })
                        })
                        .collect()
                } else {
                    // See the `segments` fallback above: gigaam/medasr never
                    // populate `transcript.words`, only `transcript.tokens`.
                    // Each token is a real, individually-timed decode unit
                    // (a CTC/RNN-T subword or wordpiece), so emit it as a
                    // word row rather than an empty array -- honest,
                    // finer-grained than a whole-utterance segment, even if
                    // it is not always a linguistic word.
                    transcript
                        .tokens
                        .iter()
                        .map(|t| {
                            json!({
                                "word": t.text,
                                "start": t.t0_ms as f64 / 1000.0,
                                "end": t.t1_ms as f64 / 1000.0,
                            })
                        })
                        .collect()
                };
                body["words"] = json!(words);
            }
            Formatted::Json(body)
        }
        ResponseFormat::Srt => return subtitle_body(transcript, plan, render_srt),
        ResponseFormat::Vtt => return subtitle_body(transcript, plan, render_vtt),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::TimestampGranularity;
    use crate::run_plan::PlannedTask;
    use transcribe_cpp::{Segment, Transcript, Word};

    fn extra() -> DiagnosticsExtra {
        DiagnosticsExtra {
            queue_wait_ms: 1,
            inference_ms: 2,
            audio_ms: 3,
            model: "m".to_string(),
            backend: "cpu".to_string(),
            fallback_reason: None,
            mel_ms: 1.0,
            encode_ms: 2.0,
            decode_ms: 3.0,
            truncated: false,
            prompt_applied: false,
            boost_words: 0,
            language_hint_applied: None,
            applied_language: None,
            language_evidence: LanguageEvidence::Unknown,
            timestamps_unavailable: false,
            target_language: None,
        }
    }

    fn plan(response_format: ResponseFormat, timestamps: TimestampGranularity) -> Plan {
        Plan {
            language: None,
            task: PlannedTask::Transcribe,
            target_language: None,
            initial_prompt: None,
            boost: Vec::new(),
            boost_weight: crate::run_plan::DEFAULT_BOOST_WEIGHT,
            temperature: None,
            timestamps,
            response_format,
            language_hint_applied: false,
            language_hint_provided: false,
            applied_language: None,
            language_evidence_hint: None,
            timestamps_explicit: false,
        }
    }

    #[test]
    fn json_format_has_text_and_diagnostics_only() {
        let t = Transcript {
            text: "hello".to_string(),
            ..Default::default()
        };
        let p = plan(ResponseFormat::Json, TimestampGranularity::None);
        let out = format_response(&t, &p, 16_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => {
                assert_eq!(v["text"], "hello");
                assert!(v.get("segments").is_none());
                assert!(v["x_diagnostics"].is_object());
            }
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn text_format_is_plain_text_only() {
        let t = Transcript {
            text: "hello".to_string(),
            ..Default::default()
        };
        let p = plan(ResponseFormat::Text, TimestampGranularity::None);
        let out = format_response(&t, &p, 16_000, &extra()).unwrap();
        assert_eq!(out, Formatted::PlainText("hello".to_string()));
    }

    fn two_segment_transcript() -> Transcript {
        Transcript {
            text: "Hi there. Bye now.".to_string(),
            segments: vec![
                Segment {
                    t0_ms: 0,
                    t1_ms: 1500,
                    text: " Hi there.".to_string(),
                    ..Default::default()
                },
                Segment {
                    t0_ms: 3_600_000,
                    t1_ms: 3_601_250,
                    text: " Bye now.".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn srt_format_renders_the_segments_as_plain_text() {
        let p = plan(ResponseFormat::Srt, TimestampGranularity::Segment);
        let out = format_response(&two_segment_transcript(), &p, 16_000, &extra()).unwrap();
        let expected = "1\n00:00:00,000 --> 00:00:01,500\nHi there.\n\n2\n01:00:00,000 --> 01:00:01,250\nBye now.\n\n";
        assert_eq!(out, Formatted::PlainText(expected.to_string()));
    }

    #[test]
    fn vtt_format_renders_the_segments_as_plain_text() {
        let p = plan(ResponseFormat::Vtt, TimestampGranularity::Segment);
        let out = format_response(&two_segment_transcript(), &p, 16_000, &extra()).unwrap();
        let expected = "WEBVTT\n\n00:00:00.000 --> 00:00:01.500\nHi there.\n\n01:00:00.000 --> 01:00:01.250\nBye now.\n\n";
        assert_eq!(out, Formatted::PlainText(expected.to_string()));
    }

    #[test]
    fn subtitles_of_token_only_models_span_the_decoded_tokens() {
        let token = |t0_ms, t1_ms, text: &str| transcribe_cpp::Token {
            t0_ms,
            t1_ms,
            text: text.to_string(),
            ..Default::default()
        };
        let t = Transcript {
            text: "hello world".to_string(),
            tokens: vec![token(400, 800, "hello"), token(900, 2100, " world")],
            ..Default::default()
        };
        let p = plan(ResponseFormat::Srt, TimestampGranularity::Segment);
        assert_eq!(
            format_response(&t, &p, 16_000, &extra()).unwrap(),
            Formatted::PlainText("1\n00:00:00,400 --> 00:00:02,100\nhello world\n\n".to_string())
        );
    }

    #[test]
    fn an_empty_transcript_gives_an_empty_srt_and_a_header_only_vtt() {
        let t = Transcript::default();
        let srt = plan(ResponseFormat::Srt, TimestampGranularity::Segment);
        let vtt = plan(ResponseFormat::Vtt, TimestampGranularity::Segment);
        assert_eq!(
            format_response(&t, &srt, 16_000, &extra()).unwrap(),
            Formatted::PlainText(String::new())
        );
        assert_eq!(
            format_response(&t, &vtt, 16_000, &extra()).unwrap(),
            Formatted::PlainText("WEBVTT\n\n".to_string())
        );
    }

    #[test]
    fn subtitles_without_any_timing_are_a_422_not_an_invented_cue() {
        let t = Transcript {
            text: "no timing".to_string(),
            ..Default::default()
        };
        for format in [ResponseFormat::Srt, ResponseFormat::Vtt] {
            let p = plan(format, TimestampGranularity::Segment);
            let err = format_response(&t, &p, 16_000, &extra()).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(err.code, "unsupported_capability");
        }
    }

    #[test]
    fn verbose_json_has_segments_duration_and_omits_words_when_not_planned() {
        let t = Transcript {
            text: "hi there".to_string(),
            segments: vec![Segment {
                t0_ms: 0,
                t1_ms: 1500,
                text: "hi there".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = plan(ResponseFormat::VerboseJson, TimestampGranularity::Segment);
        let out = format_response(&t, &p, 32_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => {
                assert_eq!(v["task"], "transcribe");
                assert_eq!(v["duration"], 2.0);
                assert_eq!(v["segments"][0]["id"], 0);
                assert_eq!(v["segments"][0]["start"], 0.0);
                assert_eq!(v["segments"][0]["end"], 1.5);
                assert!(v.get("words").is_none());
                assert!(v.get("language").is_none());
            }
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn verbose_json_includes_words_only_when_word_timestamps_planned() {
        let t = Transcript {
            words: vec![Word {
                t0_ms: 0,
                t1_ms: 500,
                text: "hi".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = plan(ResponseFormat::VerboseJson, TimestampGranularity::Word);
        let out = format_response(&t, &p, 8_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => {
                assert_eq!(v["words"][0]["word"], "hi");
                assert_eq!(v["words"][0]["start"], 0.0);
                assert_eq!(v["words"][0]["end"], 0.5);
            }
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn verbose_json_language_prefers_applied_language_then_transcript_language() {
        let t = Transcript {
            language: Some("es".to_string()),
            ..Default::default()
        };
        let p = plan(ResponseFormat::VerboseJson, TimestampGranularity::None);

        let mut e = extra();
        e.applied_language = Some("fr".to_string());
        let out = format_response(&t, &p, 16_000, &e).unwrap();
        match out {
            Formatted::Json(v) => assert_eq!(v["language"], "fr"),
            _ => panic!("expected json"),
        }

        let out2 = format_response(&t, &p, 16_000, &extra()).unwrap();
        match out2 {
            Formatted::Json(v) => assert_eq!(v["language"], "es"),
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn truncated_flag_only_present_when_true() {
        let t = Transcript::default();
        let p = plan(ResponseFormat::Json, TimestampGranularity::None);
        let out = format_response(&t, &p, 16_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => assert!(v["x_diagnostics"].get("truncated").is_none()),
            _ => panic!("expected json"),
        }

        let mut e = extra();
        e.truncated = true;
        let out2 = format_response(&t, &p, 16_000, &e).unwrap();
        match out2 {
            Formatted::Json(v) => assert_eq!(v["x_diagnostics"]["truncated"], true),
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn language_hint_applied_key_omitted_when_no_hint_was_sent() {
        let t = Transcript::default();
        let p = plan(ResponseFormat::Json, TimestampGranularity::None);
        let out = format_response(&t, &p, 16_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => {
                assert!(v["x_diagnostics"].get("language_hint_applied").is_none())
            }
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn language_hint_applied_key_present_true_or_false_when_hint_was_sent() {
        let t = Transcript::default();
        let p = plan(ResponseFormat::Json, TimestampGranularity::None);

        let mut e_false = extra();
        e_false.language_hint_applied = Some(false);
        let out = format_response(&t, &p, 16_000, &e_false).unwrap();
        match out {
            Formatted::Json(v) => assert_eq!(v["x_diagnostics"]["language_hint_applied"], false),
            _ => panic!("expected json"),
        }

        let mut e_true = extra();
        e_true.language_hint_applied = Some(true);
        let out2 = format_response(&t, &p, 16_000, &e_true).unwrap();
        match out2 {
            Formatted::Json(v) => assert_eq!(v["x_diagnostics"]["language_hint_applied"], true),
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn timestamps_unavailable_flag_only_present_when_true() {
        let t = Transcript::default();
        let p = plan(ResponseFormat::VerboseJson, TimestampGranularity::None);
        let out = format_response(&t, &p, 16_000, &extra()).unwrap();
        match out {
            Formatted::Json(v) => {
                assert!(v["x_diagnostics"].get("timestamps_unavailable").is_none())
            }
            _ => panic!("expected json"),
        }

        let mut e = extra();
        e.timestamps_unavailable = true;
        let out2 = format_response(&t, &p, 16_000, &e).unwrap();
        match out2 {
            Formatted::Json(v) => assert_eq!(v["x_diagnostics"]["timestamps_unavailable"], true),
            _ => panic!("expected json"),
        }
    }

    #[test]
    fn target_language_diagnostic_only_present_when_translated() {
        let t = Transcript::default();
        let p = plan(ResponseFormat::Json, TimestampGranularity::None);
        let Formatted::Json(plain) = format_response(&t, &p, 16_000, &extra()).unwrap() else {
            panic!("expected json");
        };
        assert!(plain["x_diagnostics"].get("target_language").is_none());

        let mut e = extra();
        e.target_language = Some("de".to_string());
        let Formatted::Json(translated) = format_response(&t, &p, 16_000, &e).unwrap() else {
            panic!("expected json");
        };
        assert_eq!(translated["x_diagnostics"]["target_language"], "de");
    }

    #[test]
    fn language_evidence_waterfall() {
        assert_eq!(
            LanguageEvidence::resolve(Some("translated_to_english"), true),
            LanguageEvidence::TranslatedToEnglish
        );
        assert_eq!(
            LanguageEvidence::resolve(Some("user_selected"), false),
            LanguageEvidence::UserSelected
        );
        assert_eq!(
            LanguageEvidence::resolve(Some("model_constrained"), false),
            LanguageEvidence::ModelConstrained
        );
        assert_eq!(
            LanguageEvidence::resolve(None, true),
            LanguageEvidence::ModelDetected
        );
        assert_eq!(
            LanguageEvidence::resolve(None, false),
            LanguageEvidence::Unknown
        );
    }
}
