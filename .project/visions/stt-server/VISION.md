---
id: vision:stt-server
title: STT Server
status: approved
description: "An independent local service that runs the models a person chooses, plus small built-in helpers."
---
# STT Server

STT Server is an independent local model service. A person installs one program that installs, loads and runs local models a person chooses (speech, AI and read-aloud), plus small built-in helpers, for Stanzo or any other application. It replaces Ollama for local AI. Clients own microphone capture, dictation sessions, chunking, speech detection, prompts and vocabulary, and editing the result.

**One program, one engine.** No helper processes, no Python, no separately shipped inference libraries. It runs on the CPU everywhere, uses the GPU when it can, and always says which one it actually used.

**Open API.** It speaks the OpenAI-compatible API, so any tool that already understands it can send it finished audio and get text back. Live transcripts stream while the person is still speaking. On finished audio it can also tell speakers apart and say who spoke when; where OpenAI has no such endpoint, the server adds its own in the same style. The server transcribes itself; there is no separate runtime behind it.

**Models.** A client may pick any downloaded model per request and the server swaps models itself. One transcription runs at a time and others wait in order; a live dictation turn goes first, and a client can free a model's memory without losing the saved default. A language the model cannot honour falls back to the closest it can, and the server says which it used. Temperature only goes to models that support it. The prompt limit comes from the model; there is no separate vocabulary field. Translation follows OpenAI's endpoint, English by default. Results can come back as SRT or WebVTT.

**Loading.** A live dictation goes first on the graphics chip, and other AI work waits. The models a client asks to keep ready stay loaded: the dictation model always, the default AI model while memory allows. After another speech model was used, the default is loaded back in the background. Any other model is let go about five minutes after its last use. A client's instructions are kept warm for every model until the model or the instructions change.

**Built-in helpers.** Small fixed models come inside the server and are never chosen or downloaded: CAM++ tells speakers apart. They run in Rust inside the server.

**Speakers.** A transcription can ask for speakers; the answer then says who spoke when, in the same response. A model that can tell speakers apart does it itself; otherwise the server uses its built-in CAM++. Each model states which it does.

Uninstalling keeps the downloaded models; they are removed only if the person ticks delete in the uninstaller.

**Honest capabilities.** Each model states which options it really supports. Clients use that to show or hide controls. The server never pretends an option worked, passes a prompt through unchanged, and never rewrites a result.

**Runs the way people need it.** By default it starts and stops with the app that uses it, installed just for that person. It can also run on its own at sign-in, or for the whole machine as a shared server. Each install has one data folder used by every way of running it. Who can reach it is in Network and access. Health reports the version and an API level clients check. Self-update keeps one previous version and returns to it if the new one cannot start.

**Open source.** It is published as an open-source project, with public releases it can update itself from. Cloud or multi-tenant hosting is out of scope.
