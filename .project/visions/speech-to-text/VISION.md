---
id: vision:stt-server:speech-to-text
title: Speech-to-text models
status: approved
description: Dictation and transcription move from transcribe-cpp to llama.cpp once parity is shown.
---

# Speech-to-text models

Dictation and file transcription. Target engine: llama.cpp, which runs NVIDIA Parakeet (#32722)
and Qwen3-ASR (#32571) through its multimodal library. Today: transcribe-cpp 0.2.3 (vendored, with
our word-boosting patch in the Parakeet decoder) runs Parakeet TDT/CTC and Whisper.
transcribe-cpp is retired only when llama.cpp matches it on: word accuracy, speed on CPU and
Vulkan, live streaming over `/v1/realtime`, and word boosting (our patch ported to llama.cpp's
Parakeet path, offered upstream). Whisper is not in llama.cpp (to confirm); until it is, Whisper
models stay on transcribe-cpp or move to CrispASR. Dictation stays on a dedicated speech model for
speed, even when a combined model can transcribe.
