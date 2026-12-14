---
id: vision:stt-server:model-catalog
title: Model catalog
status: approved
description: Which models the server offers and installs, in a fixed curated order.
---

# Model catalog

Only GGUF models are supported, downloaded only from HuggingFace; when it is unavailable the install fails and can be retried. The app's installer carries no models; the server fetches them. The curated list covers every model type in STT Server, and each model states its type and the roles it can fill.

**The person decides.** Nothing downloads until someone chooses a model, and a request never triggers a download. Recommendations follow a fixed curated order, never a guess about the hardware. Only curated, verified model files are installed; a person can also drop in their own model files and refresh. A machine-wide install can import a user's verified models.

**Models belong to the computer, not to one app.** Models live in one shared folder of their own, apart from any app, so STT Server, Stanzo, Ollama and any agent on the computer can use the same files and nothing is stored twice. The server downloads into that folder and gives each file a plain, readable name, so other tools can use it without the server. A person can choose any folder; a folder that another program manages, such as Ollama's, is only read and never changed.
