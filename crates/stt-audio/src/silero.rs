//! Silero VAD v5 (16 kHz) as a plain-Rust forward pass: no ONNX runtime is linked.
//!
//! The weights were exported once from the MIT-licensed `silero_vad.onnx` (c) Silero Team by STT Server's
//! `scripts/export_silero_weights.py` into `assets/silero_v5_16k.f32`: raw little-endian `f32` in the order
//! [`Model::load`] reads them. Their SHA-256 is pinned by a test.
//!
//! The pipeline is the Silero wrapper's: 512-sample frames (32 ms), each preceded by the last 64 samples of the
//! previous one, STFT as a convolution, four encoder convolutions, one LSTM-cell step carried across frames, a 1x1
//! decoder convolution and a sigmoid. STT Server keeps a golden test that holds it within 1e-3 of onnxruntime.
//!
//! One [`Silero`] per audio stream: it owns its state and every buffer a frame needs, so scoring a frame allocates
//! nothing and streams never wait for each other. The weights are read once and shared.

use std::sync::OnceLock;

/// The sample rate the model takes.
pub const SAMPLE_RATE: u32 = 16_000;
/// Samples per scored frame (32 ms).
pub const FRAME: usize = 512;
const CONTEXT: usize = 64;
const HIDDEN: usize = 128;
const STFT_WINDOW: usize = 256;
const STFT_HOP: usize = 128;
const BINS: usize = 129;
const KERNEL: usize = 3;
/// Context, frame and 64 samples of right-side reflection padding.
const PADDED: usize = CONTEXT + FRAME + CONTEXT;
const STFT_STEPS: usize = (PADDED - STFT_WINDOW) / STFT_HOP + 1;

/// The weights blob, compiled in.
pub const WEIGHTS: &[u8] = include_bytes!("../assets/silero_v5_16k.f32");
pub const WEIGHTS_FILE: &str = "silero_v5_16k.f32";
pub const WEIGHTS_BYTES: usize = WEIGHTS.len();
pub const WEIGHTS_SHA256: &str = "b8df2e6e32753b7aa47ab59571b0d9d0b490a223f8dc9118bb388efeaec6f8e3";

/// One encoder convolution (kernel 3, padding 1, ReLU after it). Weights are laid out `[out][tap][in]` so the
/// inner product of every tap is contiguous.
struct Conv {
    weight: Vec<f32>,
    bias: Vec<f32>,
    inputs: usize,
    stride: usize,
}

impl Conv {
    const fn out_steps(&self, steps: usize) -> usize {
        (steps + 2 - KERNEL) / self.stride + 1
    }

    /// `input` is time-major `[steps][inputs]`; writes `[out_steps][outputs]` after ReLU into `out`.
    fn forward(&self, input: &[f32], steps: usize, out: &mut [f32]) -> usize {
        let outputs = self.bias.len();
        let out_steps = self.out_steps(steps);
        for t in 0..out_steps {
            for (o, slot) in out[t * outputs..(t + 1) * outputs].iter_mut().enumerate() {
                let mut acc = self.bias[o];
                for k in 0..KERNEL {
                    // Position in the input; the padding row at either edge is zero.
                    let Some(at) = (t * self.stride + k).checked_sub(1).filter(|&p| p < steps)
                    else {
                        continue;
                    };
                    let taps = &self.weight[(o * KERNEL + k) * self.inputs..][..self.inputs];
                    acc += dot(taps, &input[at * self.inputs..][..self.inputs]);
                }
                *slot = acc.max(0.0);
            }
        }
        out_steps
    }
}

struct Model {
    /// `[2 * BINS][STFT_WINDOW]`: real rows first, then imaginary rows.
    stft_basis: Vec<f32>,
    encoder: [Conv; 4],
    /// `[4 * HIDDEN][2 * HIDDEN]`: each gate row is its input weights then its hidden weights, so one inner
    /// product over `[input, h]` gives the gate. Gate order input, forget, cell, output (PyTorch `LSTMCell`).
    lstm: Vec<f32>,
    /// `bias_ih + bias_hh`, added once at load.
    lstm_bias: Vec<f32>,
    decoder_weight: Vec<f32>,
    decoder_bias: f32,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, count: usize) -> Vec<f32> {
        let (head, rest) = self.0.split_at(count * 4);
        self.0 = rest;
        head.as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect()
    }

    /// A convolution stored `[out][in][tap]` in the blob, re-laid out `[out][tap][in]`.
    fn conv(&mut self, outputs: usize, inputs: usize, stride: usize) -> Conv {
        let stored = self.take(outputs * inputs * KERNEL);
        let mut weight = vec![0.0; stored.len()];
        for o in 0..outputs {
            for i in 0..inputs {
                for k in 0..KERNEL {
                    weight[(o * KERNEL + k) * inputs + i] = stored[(o * inputs + i) * KERNEL + k];
                }
            }
        }
        Conv {
            weight,
            bias: self.take(outputs),
            inputs,
            stride,
        }
    }
}

impl Model {
    fn load() -> Self {
        let mut reader = Reader(WEIGHTS);
        let stft_basis = reader.take(2 * BINS * STFT_WINDOW);
        let encoder = [
            reader.conv(128, BINS, 1),
            reader.conv(64, 128, 2),
            reader.conv(64, 64, 2),
            reader.conv(128, 64, 1),
        ];
        let weight_ih = reader.take(4 * HIDDEN * HIDDEN);
        let weight_hh = reader.take(4 * HIDDEN * HIDDEN);
        let bias_ih = reader.take(4 * HIDDEN);
        let bias_hh = reader.take(4 * HIDDEN);
        let mut lstm = Vec::with_capacity(4 * HIDDEN * 2 * HIDDEN);
        for g in 0..4 * HIDDEN {
            lstm.extend_from_slice(&weight_ih[g * HIDDEN..][..HIDDEN]);
            lstm.extend_from_slice(&weight_hh[g * HIDDEN..][..HIDDEN]);
        }
        let model = Self {
            stft_basis,
            encoder,
            lstm,
            lstm_bias: bias_ih.iter().zip(&bias_hh).map(|(a, b)| a + b).collect(),
            decoder_weight: reader.take(HIDDEN),
            decoder_bias: reader.take(1)[0],
        };
        assert!(
            reader.0.is_empty(),
            "embedded VAD weights have trailing data"
        );
        // The frame and context sizes fixed above leave exactly one time step after the encoder.
        let steps = model
            .encoder
            .iter()
            .fold(STFT_STEPS, |steps, conv| conv.out_steps(steps));
        assert_eq!(steps, 1);
        model
    }
}

fn model() -> &'static Model {
    static MODEL: OnceLock<Model> = OnceLock::new();
    MODEL.get_or_init(Model::load)
}

/// Inner product with independent accumulators, so the compiler can vectorise it.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut lanes = [0.0f32; 8];
    let ((a_chunks, a_tail), (b_chunks, b_tail)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let tail: f32 = a_tail.iter().zip(b_tail).map(|(x, y)| x * y).sum();
    for (x, y) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..8 {
            lanes[lane] += x[lane] * y[lane];
        }
    }
    lanes.iter().sum::<f32>() + tail
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// Silero for one audio stream: the LSTM state, the 64-sample context and the buffers of one frame.
pub struct Silero {
    model: &'static Model,
    /// `[input, h]`: the encoder's output, then the LSTM's hidden state.
    xh: [f32; 2 * HIDDEN],
    c: [f32; HIDDEN],
    context: [f32; CONTEXT],
    padded: [f32; PADDED],
    /// Large enough for every layer's output: `[STFT_STEPS][BINS]` is the biggest.
    a: Box<[f32; STFT_STEPS * BINS]>,
    b: Box<[f32; STFT_STEPS * BINS]>,
}

impl Default for Silero {
    fn default() -> Self {
        Self::new()
    }
}

impl Silero {
    /// A fresh stream (the weights are read on the first one).
    pub fn new() -> Self {
        Self {
            model: model(),
            xh: [0.0; 2 * HIDDEN],
            c: [0.0; HIDDEN],
            context: [0.0; CONTEXT],
            padded: [0.0; PADDED],
            a: Box::new([0.0; STFT_STEPS * BINS]),
            b: Box::new([0.0; STFT_STEPS * BINS]),
        }
    }

    /// The speech probability (0..1) of the stream's next frame, 16 kHz mono.
    pub fn score(&mut self, frame: &[f32; FRAME]) -> f32 {
        let model = self.model;
        let padded = &mut self.padded;
        padded[..CONTEXT].copy_from_slice(&self.context);
        padded[CONTEXT..CONTEXT + FRAME].copy_from_slice(frame);
        for i in 0..CONTEXT {
            padded[CONTEXT + FRAME + i] = padded[CONTEXT + FRAME - 2 - i];
        }
        self.context.copy_from_slice(&frame[FRAME - CONTEXT..]);

        // STFT magnitude, time-major `[time][BINS]`.
        for t in 0..STFT_STEPS {
            let window = &padded[t * STFT_HOP..][..STFT_WINDOW];
            for bin in 0..BINS {
                let real = dot(
                    &model.stft_basis[bin * STFT_WINDOW..][..STFT_WINDOW],
                    window,
                );
                let imag = dot(
                    &model.stft_basis[(BINS + bin) * STFT_WINDOW..][..STFT_WINDOW],
                    window,
                );
                self.a[t * BINS + bin] = (real * real + imag * imag).sqrt();
            }
        }

        let (mut input, mut output) = (&mut self.a, &mut self.b);
        let mut steps = STFT_STEPS;
        for conv in &model.encoder {
            steps = conv.forward(&input[..steps * conv.inputs], steps, &mut output[..]);
            std::mem::swap(&mut input, &mut output);
        }
        self.xh[..HIDDEN].copy_from_slice(&input[..HIDDEN]);

        let mut gates = [0.0f32; 4 * HIDDEN];
        for (g, gate) in gates.iter_mut().enumerate() {
            *gate = model.lstm_bias[g] + dot(&model.lstm[g * 2 * HIDDEN..][..2 * HIDDEN], &self.xh);
        }
        let mut decoded = model.decoder_bias;
        for j in 0..HIDDEN {
            let input = sigmoid(gates[j]);
            let forget = sigmoid(gates[HIDDEN + j]);
            let cell = gates[2 * HIDDEN + j].tanh();
            let output = sigmoid(gates[3 * HIDDEN + j]);
            self.c[j] = forget * self.c[j] + input * cell;
            let h = output * self.c[j].tanh();
            self.xh[HIDDEN + j] = h;
            decoded += model.decoder_weight[j] * h.max(0.0);
        }
        sigmoid(decoded)
    }
}

/// The speech probability of every [`FRAME`]-sample frame of 16 kHz mono audio; a short last frame is zero-padded.
pub fn frame_probabilities(samples: &[f32]) -> Vec<f32> {
    let mut silero = Silero::new();
    samples
        .chunks(FRAME)
        .map(|chunk| {
            let mut frame = [0.0f32; FRAME];
            frame[..chunk.len()].copy_from_slice(chunk);
            silero.score(&frame)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn embedded_weights_are_the_exported_blob() {
        assert_eq!(WEIGHTS_BYTES, 309_633 * 4);
        assert_eq!(format!("{:x}", Sha256::digest(WEIGHTS)), WEIGHTS_SHA256);
    }

    #[test]
    fn silence_scores_low_and_frames_carry_their_context() {
        let mut silero = Silero::new();
        assert!(silero.score(&[0.0; FRAME]) < 0.1);
        let frame: [f32; FRAME] = std::array::from_fn(|i| (i as f32 * 0.05).sin() * 0.1);
        silero.score(&frame);
        assert_eq!(silero.context[..], frame[FRAME - CONTEXT..]);
    }
}
