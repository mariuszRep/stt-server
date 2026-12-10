---
id: vision:stt-server:access
title: Network and access
status: approved
description: "Who can reach the server and how: local, network, Tailscale, tokens and roles."
---

# Network and access

It listens only on the person's own computer. Other devices or a network are an explicit choice, and then every request needs a token: ordinary users run models, only an administrator changes models or settings. Browsers are refused unless explicitly allowed. On a shared server every local user can transcribe and see models without a secret file. Network access works only on a network Windows marks private, and Tailscale mode only through the Tailscale address; otherwise it stays local and says so.

**Per user and machine-wide.** A per-user install needs no admin; a machine-wide one needs admin once and alone has the Windows Service. Each user's server prefers the default port, records the one it took, and has its own token.
