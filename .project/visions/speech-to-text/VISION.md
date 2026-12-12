---
id: vision:stt-server:speech-to-text
title: Speech-to-text models
status: approved
description: transcribe-cpp is the speech engine for the whole speech catalog, Parakeet Unified included.
---

# Speech-to-text models

Dictation and file transcription run on transcribe-cpp 0.2.3 (vendored, with our word-boosting
patch in the Parakeet decoder), which runs the whole speech catalog. It is the speech engine for
good, not a stage before llama.cpp: llama.cpp runs only a few of these families (Voxtral, Granite
Speech, likely Qwen3-ASR and Cohere Transcribe) and none of Parakeet's decoders. Speech models
that llama.cpp could also run stay on transcribe-cpp, so one model never runs two ways. The
vendored copy (ggml 0.20.2) is brought up to upstream transcribe.cpp with the patch carried over.
Dictation stays on a dedicated speech model for speed, even when a combined model can transcribe.
