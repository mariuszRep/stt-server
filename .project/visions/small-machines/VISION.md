---
id: vision:stt-server:small-machines
title: Small machines
status: approved
description: Mixture-of-experts models run with little graphics memory using Magnitude-style expert tiers.
---

# Small machines

Mixture-of-experts models run with little graphics memory by placing experts in three tiers,
following Magnitude's method: most-used experts on the graphics chip, the next in RAM, the rest on
disk, with upcoming experts predicted from the router and loaded ahead of use. In steps:
1. Experts in RAM at load time (llama.cpp's expert override, `tensor_buft_overrides`), model file
   memory-mapped so disk is the last tier.
2. Measure on small machines. Only if it pays off: a hot-expert cache on Vulkan, counting each
   expert's use with a decaying counter and keeping the hottest resident (as in llama.cpp PR
   #26563, closed, CUDA only). Basis: about 15–20% of experts handle about 80% of tokens (issue
   #20757). ggml hooks: the scheduler's eval callback after the router's top-k, async copies and
   events, an expert lookup table in MUL_MAT_ID. Vulkan MUL_MAT_ID is still being tuned upstream.
3. Disk reads with prediction and prefetch (Magnitude; SGLang SSD Expert Pack; DALI, ProMoE).
The cache is offered upstream to llama.cpp so it is not carried alone.
