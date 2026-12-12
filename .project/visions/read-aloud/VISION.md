---
id: vision:stt-server:read-aloud
title: Read-aloud models
status: approved
description: A small text-to-speech model through /v1/audio/speech, Pocket TTS first.
---

# Read-aloud models

A small read-aloud model through `/v1/audio/speech`. First: Pocket TTS (Kyutai, about 100M
parameters, English) built into llama.cpp (#26871, `/v1/audio/speech` in #31763). Other languages:
Kokoro-82M or Qwen3-TTS, through llama.cpp when supported there, otherwise CrispASR (to confirm).
Rejected: Piper, Supertonic, Kitten (ONNX Runtime), OuteTTS and Orpheus (too slow on CPU),
Chatterbox, Sesame CSM, VibeVoice (PyTorch). The read-aloud role, kept small.
