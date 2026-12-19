---
id: vision:local-model-platform
title: Local model platform
status: approved
description: stt-sdk combines cloud providers and STT Server, the local provider that works like any cloud one.
---

# Local model platform

The local model platform gives any application one way to use AI models, local or cloud. stt-sdk combines the cloud providers and STT Server behind one interface. STT Server is the local provider: it works exactly like a cloud provider, through the same OpenAI-style API, but runs on the person's machine and manages the full range of local models itself. The two stay separate projects: stt-sdk never depends on server code, and the server never depends on stt-sdk. Applications such as Stanzo use the platform through stt-sdk. Branch and release rules follow Stanzo's AGENTS.md until the platform has its own. Every server goal is accepted after the server's own tests, a check with the official OpenAI client and Stanzo's speech tests pass with the new build. Before a public release, Stanzo's full test passes with the build that will ship, then the UAT candidate is checked by hand.
