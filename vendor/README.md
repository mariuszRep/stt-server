# vendor

Local copies of two crates.io packages, used through `[patch.crates-io]` in `Cargo.toml`:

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
