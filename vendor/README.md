# vendor

Local copies of three crates.io packages (llama-cpp-sys-2 is described at the end), used through `[patch.crates-io]` in `Cargo.toml`:

| Folder | Package | Upstream |
|---|---|---|
| `transcribe-cpp` | `transcribe-cpp` 0.2.3 | https://github.com/handy-computer/transcribe.cpp (MIT) |
| `transcribe-cpp-sys` | `transcribe-cpp-sys` 0.2.3 | the same repository |

They are the published packages, byte for byte, plus one change: **word boosting in the Parakeet
decoder**. The decoder is C++ inside `transcribe-cpp-sys`, so the change cannot live in this
repository's own code.

## The change

Every changed place is marked `LOCAL PATCH (stt-server)`.

| File | What |
|---|---|
| `transcribe-cpp-sys/src/arch/parakeet/boost.h`, `boost.cpp` | new: the words compiled against the model's pieces, and the tracker that follows them through a decode |
| `transcribe-cpp-sys/src/arch/parakeet/decoder.cpp`, `decoder.h` | the TDT and RNN-T greedy loops take an optional tracker; without one they are the unchanged loops |
| `transcribe-cpp-sys/src/arch/parakeet/model.cpp` | reads the run extension, builds the tracker, accepts the extension kind on the run slot; the two new C functions |
| `transcribe-cpp-sys/include/transcribe/parakeet.h` | `transcribe_parakeet_boost_ext`, its kind, `transcribe_parakeet_boost_simulate` (test support) |
| `transcribe-cpp-sys/src/CMakeLists.txt` | `boost.cpp` in the source list |
| `transcribe-cpp-sys/bindings/rust/sys/src/transcribe_sys.rs` | the Rust declarations, added by hand at the end (the generator was not run; the abihash is upstream's) |
| `transcribe-cpp/src/family.rs`, `lib.rs` | `ParakeetBoostOptions`, `RunExtension::ParakeetBoost` |

How it decides is described at the top of `boost.h`. Tests: `tests/parakeet_boost.rs` (the boosted
loop over scripted logits, no model). Measuring it on real clips: `examples/boost_eval.rs`.

## Moving to a newer transcribe-cpp

Replace both folders with the new packages (from `~/.cargo/registry/src/*/`, without `.cargo-ok`),
re-apply the places marked `LOCAL PATCH (stt-server)`, and update the version in `Cargo.toml`.
If upstream gains word boosting of its own, drop this folder and the `[patch.crates-io]` section.

## llama.cpp, through llama-cpp-2

`llama-cpp-2` is a normal crates.io dependency, pinned exactly in `Cargo.toml`. It builds llama.cpp
from source as its own DLLs (feature `dynamic-link`, so `llama.dll`, `ggml.dll`, `ggml-base.dll`,
`ggml-cpu.dll`, `ggml-vulkan.dll`, `mtmd.dll`, `llama-common.dll`), so llama.cpp's ggml 0.26.0 never
meets the ggml 0.20.2 that `transcribe-cpp-sys` links statically into the executable.

| Crate | Pinned version | Vendors |
|---|---|---|
| `llama-cpp-2` | `=0.1.161`, features `common`, `dynamic-link`, `vulkan`, `mtmd` (no defaults) | crates.io |
| `llama-cpp-sys-2` | `=0.1.161`, here as `vendor/llama-cpp-sys-2` | llama.cpp commit `d81235049384534c167caea52b85a694f6103d14` (2026-10-05, "llama.cpp : bump version to 0.6.0 (#29997)"), the submodule at `utilityai/llama-cpp-rs` commit `e7af607ebd5ec2932709ef918c17cca2f9b0fce4` |

`vendor/llama-cpp-sys-2` is the published package plus four changes, each marked `LOCAL PATCH (stt-server)`:

1. `build.rs`, `windows_build_root`: the CMake build and its install prefix move to a short real directory,
   `lcs\<hash>` under `%LOCALAPPDATA%`, else `%TEMP%`, else `%USERPROFILE%` (`scripts/build-local.ps1` clears
   the first two), and the build uses Ninja when `ninja` is on `PATH`. The stock script fails on this machine:
   MSBuild's FileTracker cannot handle the paths the Vulkan shader generator nests (a Windows MAX_PATH limit that
   `LongPathsEnabled` does not lift; a junction to `OUT_DIR` does not help because CMake resolves it to the long
   real path), and with the Visual Studio generator on CMake 4.4 the ExternalProject steps run out of order. The
   libraries therefore land in that short directory, not under the target folder; `cargo clean` does not remove it.
2. `build.rs`, `extract_lib_assets` and `place_asset`: on MSVC the crate's own "copy the DLLs next to the binary"
   step looked for `*.lib` and copied nothing, and it hard-linked (which cannot cross drives and never replaced a
   stale file). It now finds the `*.dll` files and copies them into `<target>\<profile>`, `examples` and `deps`
   (so `cargo test` finds them too). `scripts/build-local.ps1` checks that they are beside the exe.
3. `wrapper_chat.h`, `wrapper_chat.cpp` (new, built with the `common` feature, included from `wrapper.h`):
   llama.cpp's own chat code behind a small C interface, `llama_rs_chat_*`. `llama-cpp-2` 0.1.161 exposes from
   `common` only the JSON-schema-to-grammar converter, lazy-grammar samplers, parameter fitting and speculative
   decoding; it does **not** expose `common_chat_templates_*`, `common_chat_parse` (the tool-call and reasoning
   parsers) or `common_sampler`, and its `LlamaModel` and `LlamaContext` hide the raw pointers. The wrapper calls
   exactly what `llama-server` calls for a chat completion (`common_chat_templates_init/apply`,
   `common_chat_msgs_parse_oaicompat`, `common_chat_tools_parse_oaicompat`, `common_chat_parse` with the PEG
   parser, `common_chat_msg_diff`, and `common_sampler_*` with the lazy grammar and trigger tokens). No parser is
   written here. `src/llama_chat.rs` drives it; `src/llama_engine.rs` holds the model. `llama_rs_decode` is there
   too: `llama_decode` with C++ exceptions turned into an error, because one that reaches Rust ends the process.
4. `llama.cpp/ggml/src/ggml-vulkan/ggml-vulkan.cpp`: an integrated GPU gets its work in pieces of at most 8 graph
   nodes instead of 100. On an Iris Xe a 6000-token prompt of a 4B model otherwise ran past Windows' limit for one
   submission and the device was lost; the smaller pieces took the same time. `GGML_VK_MAX_NODES_PER_SUBMIT` in the
   environment still overrides it, which is how the loss can be provoked (set it to 100).

Things to know when building or shipping it:

- Building needs LLVM's `libclang.dll` (`LIBCLANG_PATH`, bindgen) and Ninja (Visual Studio Build
  Tools ship one); see the environment block in `AGENTS.md`.
- The DLLs must use the dynamic C runtime. `LLAMA_STATIC_CRT=1` (or `CMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded`)
  gives every DLL its own CRT, and a `FILE*` that `ggml-base.dll` opens then crashes `llama.dll` when it
  reads the model (`0xC0000409` inside `llama.dll`). The DLLs therefore import `MSVCP140.dll`, `VCRUNTIME140.dll`
  and `VCRUNTIME140_1.dll`; the program that loads them has to find those (installed redistributable or
  copies in the same folder).
- The DLLs are built in `lcs\<hash>\bin` under the directory the patch picked and copied beside the binary
  (patch 2). A program that ships the exe ships them with it, plus the three runtime DLLs (`scripts/build-local.ps1`
  copies those from `System32`; `whisper-vibes/scripts/stage-stt-runtime.mjs` stages all ten beside the sidecar).
- The wrapper is compiled with the program's static runtime (`/MT`) while the DLLs use `/MD`; only plain C types,
  `char*` strings freed by the wrapper's own `free` function, and no C++ exception cross that boundary.
- Never call a `ggml_*` function from Rust (`src/llama_engine.rs` explains why).

## Moving to a newer llama-cpp-2

Copy the new `llama-cpp-sys-2` package over `vendor/llama-cpp-sys-2` (without `.cargo-ok`), re-apply the
`LOCAL PATCH (stt-server)` function and its call, and update both pinned versions and the commit above.
