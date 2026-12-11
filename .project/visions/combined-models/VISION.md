---
id: vision:stt-server:combined-models
title: Combined models
status: approved
description: Image, sound and text in, text out, through llama.cpp's multimodal library.
---

# Combined models

Models that take image, sound and text together, through libmtmd: Qwen2.5-Omni (3B, 7B),
Qwen3-Omni 30B-A3B, Gemma 4 E2B/E4B; audio plus text: Ultravox 0.5, Voxtral Mini 3B, Qwen3-ASR.
They answer in text only: no ggml engine runs their speech output (checked 2026-12; only NVIDIA
TensorRT-Edge-LLM does). Spoken answers go through the read-aloud model. One combined model can
fill several roles at once.
