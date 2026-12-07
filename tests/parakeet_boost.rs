//! Word boosting in the Parakeet decoder (the local patch under `vendor/`, see `vendor/README.md`):
//! the boosted greedy loop over scripted logits, no model.
//!
//! Each frame of a script offers pieces with a logit; the highest is what the plain decoder
//! writes. After one piece on a frame the script offers the blank, so every frame writes one
//! piece (or none, for a frame of silence).

use std::ffi::CString;
use std::os::raw::c_char;

use transcribe_cpp::sys::transcribe_parakeet_boost_simulate;

const PIECES: [&str; 12] = [
    "\u{2581}the",
    "\u{2581}cl",
    "oud",
    "\u{2581}Cl",
    "aude",
    "\u{2581}is",
    "s",
    ".",
    "\u{2581}",
    "C",
    "l",
    "\u{2581}here",
];
const BLANK: usize = PIECES.len();
const OFF: f32 = -20.0;

fn id(piece: &str) -> usize {
    if piece == "~" {
        return BLANK;
    }
    let text = piece.replace('_', "\u{2581}");
    PIECES
        .iter()
        .position(|p| *p == text)
        .unwrap_or_else(|| panic!("no piece {piece}"))
}

/// One frame: the pieces it offers (`_` for the word-start mark, `~` for the blank) with their
/// logits. `&[]` is silence.
type Frame<'a> = &'a [(&'a str, f32)];

fn decode(frames: &[Frame], words: &[&str], weight: f32) -> String {
    let classes = PIECES.len() + 1;
    let mut logits = Vec::with_capacity(frames.len() * 2 * classes);
    for frame in frames {
        let mut first = vec![OFF; classes];
        for (piece, logit) in *frame {
            first[id(piece)] = *logit;
        }
        if frame.is_empty() {
            first[BLANK] = 10.0;
        }
        let mut then = vec![OFF; classes];
        then[BLANK] = 10.0;
        logits.extend(first);
        logits.extend(then);
    }
    let pieces: Vec<CString> = PIECES.iter().map(|p| CString::new(*p).unwrap()).collect();
    let piece_ptrs: Vec<*const c_char> = pieces.iter().map(|p| p.as_ptr()).collect();
    let words: Vec<CString> = words.iter().map(|w| CString::new(*w).unwrap()).collect();
    let word_ptrs: Vec<*const c_char> = words.iter().map(|w| w.as_ptr()).collect();
    let mut out = vec![0i32; 64];
    let n = unsafe {
        transcribe_parakeet_boost_simulate(
            piece_ptrs.as_ptr(),
            piece_ptrs.len() as i32,
            if word_ptrs.is_empty() {
                std::ptr::null()
            } else {
                word_ptrs.as_ptr()
            },
            word_ptrs.len() as i32,
            weight,
            logits.as_ptr(),
            frames.len() as i32,
            2,
            out.as_mut_ptr(),
            out.len() as i32,
        )
    };
    assert!(n >= 0, "simulate refused its arguments");
    out[..n as usize]
        .iter()
        .map(|&i| PIECES[i as usize])
        .collect::<String>()
        .replace('\u{2581}', " ")
        .trim()
        .to_owned()
}

/// "the cloud is", with "Claude" a close second on both of its pieces.
const CLOUD: [Frame; 4] = [
    &[("_the", 10.0)],
    &[("_cl", 10.0), ("_Cl", 8.5)],
    &[("oud", 10.0), ("aude", 8.5)],
    &[("_is", 10.0)],
];

#[test]
fn without_words_or_weight_the_decode_is_the_plain_one() {
    assert_eq!(decode(&CLOUD, &[], 3.0), "the cloud is");
    assert_eq!(decode(&CLOUD, &["Claude"], 0.0), "the cloud is");
    assert_eq!(decode(&CLOUD, &["   "], 3.0), "the cloud is");
}

#[test]
fn a_close_second_that_spells_a_word_is_written() {
    assert_eq!(decode(&CLOUD, &["Claude"], 2.0), "the Claude is");
}

#[test]
fn the_bonus_is_per_piece_and_no_more_than_the_weight() {
    // 1.5 behind on each piece: a weight of 1 does not reach.
    assert_eq!(decode(&CLOUD, &["Claude"], 1.0), "the cloud is");
}

#[test]
fn a_word_that_is_not_completed_leaves_nothing_behind() {
    // The first piece is within reach, the second is not: the started word is taken back whole.
    let frames: [Frame; 4] = [
        &[("_the", 10.0)],
        &[("_cl", 10.0), ("_Cl", 8.5)],
        &[("oud", 10.0), ("aude", 5.0)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the cloud is");
}

#[test]
fn a_word_cut_off_by_the_end_of_the_audio_is_taken_back() {
    let frames: [Frame; 2] = [&[("_the", 10.0)], &[("_cl", 10.0), ("_Cl", 8.5)]];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the cl");
}

#[test]
fn a_word_completed_at_the_end_of_the_audio_stays() {
    assert_eq!(decode(&CLOUD[..3], &["Claude"], 2.0), "the Claude");
}

#[test]
fn a_boosted_word_must_end_where_a_word_ends() {
    // "Claude" + "s" would be a longer word: taken back. A full stop ends the word: kept.
    let mut frames: Vec<Frame> = CLOUD[..3].to_vec();
    frames.push(&[("s", 10.0)]);
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the clouds");
    frames[3] = &[(".", 10.0)];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the Claude.");
}

#[test]
fn silence_inside_a_word_does_not_break_it() {
    let frames: [Frame; 5] = [CLOUD[0], CLOUD[1], &[], CLOUD[2], CLOUD[3]];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the Claude is");
}

#[test]
fn any_cut_of_the_word_into_pieces_follows_it() {
    // No "_Cl" on offer: the word start mark, "C", "l" spell the same start.
    let frames: [Frame; 5] = [
        &[("_cl", 10.0), ("_", 8.5)],
        &[("oud", 10.0), ("C", 8.5)],
        &[("_is", 10.0), ("l", 8.5)],
        &[("_here", 10.0), ("aude", 8.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "Claude is");
    assert_eq!(decode(&frames, &[], 2.0), "cloud is here is");
}

#[test]
fn a_lower_case_word_may_open_with_a_capital() {
    // The decoder wants "Cl" + "aude"; boosting "cloud" reaches "oud" after either "cl" or "Cl".
    let frames: [Frame; 3] = [
        &[("_Cl", 10.0)],
        &[("aude", 10.0), ("oud", 8.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&frames, &["cloud"], 2.0), "Cloud is");
    // A word written with a capital is written with it, and never matched in lower case.
    assert_eq!(decode(&CLOUD, &["Cloud"], 2.0), "the Cloud is");
    let lower: [Frame; 3] = [
        &[("_cl", 10.0)],
        &[("oud", 10.0), ("aude", 8.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&lower, &["Claude"], 2.0), "cloud is");
}

#[test]
fn a_phrase_is_followed_across_its_words() {
    let frames: [Frame; 4] = [
        &[("_the", 10.0)],
        &[("_cl", 10.0), ("_Cl", 8.5)],
        &[("oud", 10.0), ("aude", 8.5)],
        &[("_is", 10.0), ("_here", 8.5)],
    ];
    assert_eq!(decode(&frames, &["Claude here"], 2.0), "the Claude here");
    // The phrase's second word never comes: the whole phrase is taken back.
    assert_eq!(decode(&CLOUD, &["Claude here"], 1.6), "the cloud is");
}

#[test]
fn words_the_decoder_writes_anyway_are_left_alone() {
    let frames: [Frame; 3] = [&[("_Cl", 10.0)], &[("aude", 10.0)], &[("_is", 10.0)]];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "Claude is");
    assert_eq!(decode(&frames, &["cloud", "the"], 2.0), "Claude is");
}

#[test]
fn two_words_in_a_row_are_both_written() {
    let frames: [Frame; 4] = [
        &[("_cl", 10.0), ("_Cl", 8.5)],
        &[("oud", 10.0), ("aude", 8.5)],
        &[("_is", 10.0), ("_here", 8.5)],
        &[("_the", 10.0)],
    ];
    assert_eq!(decode(&frames, &["Claude", "here"], 2.0), "Claude here the");
}

#[test]
fn a_word_is_never_opened_over_silence() {
    // The blank leads and "here" is well within the weight: nobody said it, nothing is written.
    let frames: [Frame; 3] = [
        &[("_the", 10.0)],
        &[("~", 10.0), ("_here", 9.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&frames, &["here"], 2.0), "the is");
    // In place of a spoken piece it is.
    let spoken: [Frame; 3] = [
        &[("_the", 10.0)],
        &[("_is", 10.0), ("_here", 9.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&spoken, &["here"], 2.0), "the here is");
}

#[test]
fn a_word_that_was_opened_may_go_on_over_the_blank() {
    // The decoder would rather wait a frame than write "aude": the bonus still carries the word.
    let frames: [Frame; 4] = [
        &[("_the", 10.0)],
        &[("_cl", 10.0), ("_Cl", 8.5)],
        &[("~", 10.0), ("aude", 8.5)],
        &[("_is", 10.0)],
    ];
    assert_eq!(decode(&frames, &["Claude"], 2.0), "the Claude is");
}
