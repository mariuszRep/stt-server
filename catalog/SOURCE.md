# Source and admission

`handy-2026-08-17.json` is an unmodified copy of Handy's generated catalog from local
commit `8f9cf53cd1410cda26beea39ff802ac306e39585`, generated on
2026-08-17. SHA-256 of this copy:
`A05FEBCFDFD79E32A9C9CD16105CD7255D30F69D6268DAC11BB761E71A59BA20`.
Handy is MIT licensed, Copyright (c) 2025 CJ Pais. The catalog records upstream model
licences separately; Handy's licence does not grant redistribution rights to the models.

The catalog's `speed_score` and `accuracy_score` are Handy display scores derived from
model-card benchmark fields. Its `recommended_rank` is editorial curation. Neither is
a measurement made by this server. Preserve them as source-labelled metadata. The
source catalog is a reference inventory, not an automatic install allowlist. An artifact
becomes installable only after this project's licence, immutable revision, size, hash,
backend, and transcription checks admit it.

## language-models.json

Language models are not in Handy's catalog, so this project keeps its own entries in
`language-models.json` (same entry shape, `role: "language"`, merged after Handy's at startup).
Today it has one: `Qwen/Qwen3-0.6B-GGUF` at revision `23749fefcc72300e3a2ad315e1317431b06b590a`,
file `Qwen3-0.6B-Q8_0.gguf` (Apache-2.0). Its size and SHA-256 were read from the Hugging Face
file listing for that revision; they have **not yet been checked against a downloaded copy**. The
install flow verifies the download against them, so a wrong value shows up as `hash_mismatch`
on the first install.
