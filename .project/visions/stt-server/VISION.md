---
id: vision:stt-server
title: STT Server
status: approved
description: "An independent local service that runs models of every kind: speech, AI and read-aloud."
---
# STT Server

STT Server is an independent local model service. A person installs one program that installs, loads and runs local models of every kind (speech, AI and read-aloud) for Stanzo or any other application. It replaces Ollama for local AI. Clients own microphone capture, dictation sessions, chunking, live speech detection, prompts and vocabulary, and editing the result.

**One program, one engine.** No helper processes, no Python, no separately shipped inference libraries. It runs on the CPU everywhere, uses the GPU when it can, and always says which one it actually used.

**Open API.** It speaks the OpenAI-compatible API, so any tool that already understands it can send it finished audio and get text back. Live transcripts stream while the person is still speaking. On finished audio it can also detect speech, tell speakers apart, and say who spoke when. The server transcribes itself; there is no separate runtime behind it.

**The person decides.** Nothing downloads until someone chooses a model, and a request never triggers a download. Recommendations follow a fixed curated order, never a guess about the hardware. Only curated, verified model files are installed; a person can also drop in their own model files and refresh.

**Honest capabilities.** Each model states which options it really supports. Clients use that to show or hide controls. The server never pretends an option worked, passes a prompt through unchanged, and never rewrites a result.

**Runs the way people need it.** By default it starts and stops with the app that uses it, installed just for that person. It can also run on its own at sign-in, or for the whole machine as a shared server. Each install keeps its models in one place.

**Safe by default.** It listens only on the person's own computer. Other devices or a network are an explicit choice, and then every request needs a token: ordinary users run models, only an administrator changes models or settings. Browsers are refused unless explicitly allowed.

**Open source.** It is published as an open-source project, with public releases it can update itself from. Cloud or multi-tenant hosting is out of scope.
