---
id: vision:stt-server:vision-models
title: Vision models
status: approved
description: Image understanding through llama.cpp's multimodal library.
---

# Vision models

Image understanding through llama.cpp's multimodal library (libmtmd): image plus text in, text
out, via `image_url` parts in `/v1/chat/completions`. Families as of 2026-12: Gemma 3/4,
Qwen2/2.5-VL, SmolVLM, InternVL, Pixtral, Mistral Small 3.1, Llama 4 Scout, Moondream2. A vision
model fills the language role when chosen as the language model. libmtmd is marked experimental
upstream; the pinned version is tested before each update.
