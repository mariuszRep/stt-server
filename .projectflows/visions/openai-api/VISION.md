---
id: vision:stt-server:openai-api
title: OpenAI API for every model type
status: approved
description: Every model type is served through OpenAI-style endpoints, fully usable from stt-sdk.
---

# OpenAI API for every model type

Every model type is served the way OpenAI serves it, so any OpenAI client and stt-sdk can use all
of them without special code. Where OpenAI has an endpoint, the server follows it, including
streaming; where it has none, the server adds one in the same style and says so.

| Model type | Endpoint |
|---|---|
| Language, vision, combined | `POST /v1/chat/completions`: text, `image_url` and `input_audio` content parts; streaming (SSE); tools / function calling; `response_format` with JSON schema |
| Speech-to-text | `POST /v1/audio/transcriptions`, `POST /v1/audio/translations` (exist) |
| Live speech | `GET /v1/realtime` (exists, transcription); conversation sessions not planned |
| Read-aloud | `POST /v1/audio/speech`: `model`, `input`, `voice`, `response_format`, `speed`, streaming |
| Embeddings | `POST /v1/embeddings` |
| All | `GET /v1/models` lists every model with its type and roles |
| Server extensions (exist) | `/v1/audio/vad`, `/v1/audio/embeddings` (speakers), `/v1/audio/diarize`, `/models/manage/*`, `/v1/local/*` |

Each model states which options it really supports (Honest capabilities, in STT Server); an
unsupported option is refused, never pretended.

**stt-sdk.** stt-sdk stays a separate project that combines cloud providers and STT Server behind one interface. To stt-sdk, STT Server is one more provider: it works exactly like a cloud provider, through the same OpenAI-style API, except that it is local and manages the full range of local models itself. Nothing in the server depends on stt-sdk, and stt-sdk never depends on server code. What stt-sdk adds to cover the new model types (chat, vision, read-aloud, embeddings) is that project's own vision change.

Not included (decided 2026-12-11): the Responses API (`/v1/responses`), which can later be added over the same engine; image generation (`/v1/images`), fine-tuning,
files, batches, assistants.
