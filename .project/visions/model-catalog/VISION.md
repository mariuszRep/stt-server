---
id: vision:stt-server:model-catalog
title: Model catalog
status: approved
description: Which models the server offers and installs, in a fixed curated order.
---

# Model catalog

Only GGUF models are supported, downloaded only from HuggingFace; when it is unavailable the install fails and can be retried. The app's installer carries no models; the server fetches them. The curated list covers every model type in STT Server, and each model states its type and the roles it can fill.

**The person decides.** Nothing downloads until someone chooses a model, and a request never triggers a download. Recommendations follow a fixed curated order, never a guess about the hardware. Only curated, verified model files are installed; a person can also drop in their own model files and refresh. A machine-wide install can import a user's verified models.
