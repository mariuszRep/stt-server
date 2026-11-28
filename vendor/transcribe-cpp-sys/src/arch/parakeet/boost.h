// arch/parakeet/boost.h - word boosting for the greedy transducer decode.
//
// LOCAL PATCH (stt-server, not upstream transcribe.cpp 0.2.3). See
// vendor/README.md in the stt-server repository.
//
// What it does: the caller names words it expects (a user's vocabulary).
// While the decoder's emitted pieces spell the start of one of them, every
// piece that continues the spelling gets `weight` added to its logit before
// the greedy pick. A word is opened only in place of another piece, never in
// place of the blank (over silence). A word that the boost had to push (at
// least one pick differed from the plain argmax) is kept only when it is
// completed and followed by a word boundary; otherwise the decoder is rolled
// back to the state before the first pushed pick and continues plainly, so a
// cancelled word leaves no trace in the output.
//
// Matching is on the pieces' text, not on one tokenization: any way of
// cutting the word into the model's pieces follows the word.
//
// Pure logic, no ggml: the decode loops in decoder.cpp own the model state
// and its snapshot; this file only decides.

#pragma once

#include <cstdint>
#include <string>
#include <utility>
#include <vector>

namespace transcribe::parakeet {

// The words, compiled against one model's pieces. Built per run.
class BoostTable {
public:
    // One step along a word: taking piece `id` at byte offset `from` of
    // word `word` lands on byte offset `to`.
    struct Step {
        int32_t id;
        int32_t word;
        int32_t to;
    };

    // `pieces[id]` is the text of piece `id` (SentencePiece form, U+2581
    // marks a word start). Ids at or past pieces.size() never match.
    // Words that cannot be spelled with the pieces are dropped.
    void build(const std::vector<std::string> & pieces, const char * const * words, int n_words, float weight);

    bool  empty() const { return starts_.empty() || weight_ <= 0.0f; }
    float weight() const { return weight_; }
    int   n_words() const { return static_cast<int>(words_.size()); }

    const std::vector<Step> & starts() const { return starts_; }
    // Steps that leave (word, from).
    const std::vector<Step> & steps(int word, int from) const {
        return next_[static_cast<size_t>(word)][static_cast<size_t>(from)];
    }
    int  word_len(int word) const { return static_cast<int>(words_[static_cast<size_t>(word)].size()); }
    bool is_boundary(int id) const {
        return id >= 0 && static_cast<size_t>(id) < boundary_.size() && boundary_[static_cast<size_t>(id)];
    }

private:
    float                                       weight_ = 0.0f;
    std::vector<std::string>                    words_;     // "▁word" bytes
    std::vector<std::vector<std::vector<Step>>> next_;      // [word][from] -> steps
    std::vector<Step>                           starts_;    // every word's steps from offset 0
    std::vector<bool>                           boundary_;  // piece starts a word or is punctuation
};

// What the decode loop does with one pick.
struct BoostPick {
    enum class Action { Take, Rollback };
    Action action   = Action::Take;
    int    token    = 0;      // the token to take (Action::Take)
    bool   snapshot = false;  // save the decoder state BEFORE applying this pick
};

// Follows the words through one decode. One per decode call.
class BoostTracker {
public:
    // `n_frames` sizes the budget of rolled-back picks (the tracker turns
    // itself off once it is spent, so a decode stays linear in the audio).
    BoostTracker(const BoostTable & table, int blank_id, int n_frames);

    // Decide one pick. `logits` are the n token logits of this decode
    // step, `plain` their argmax, `frame` the encoder frame.
    //   Take      -> emit `token` (blank included). When `snapshot` is
    //                set, save the decoder state first.
    //   Rollback  -> restore the saved state and decide again; nothing of
    //                this step is applied.
    BoostPick decide(const float * logits, int n, int plain, int frame);

    // The audio ended. True -> restore the saved state and keep decoding.
    bool rollback_at_end();

    int n_kept() const { return n_kept_; }
    int n_cancelled() const { return n_cancelled_; }

private:
    struct At {
        int32_t word;
        int32_t at;
    };

    // Moves `from` (or the word starts when `from` is null) over piece
    // `id` into `out`; returns true when a word ended on this piece.
    bool advance(const std::vector<At> * from, int id, std::vector<At> & out) const;
    bool cancel();
    void keep();

    const BoostTable & t_;
    int                blank_;
    std::vector<At>    active_;   // words being spelled
    std::vector<At>    scratch_;
    bool               ended_         = false;  // a word is spelled, its boundary not seen yet
    bool               pushed_        = false;  // a pick differed from the plain argmax; a snapshot exists
    int                pushed_frame_  = 0;
    int                pushed_picks_  = 0;
    int                quiet_frame_   = -1;     // no pushing on this frame (a rollback landed here)
    int                budget_        = 0;
    bool               off_           = false;
    int                n_kept_        = 0;
    int                n_cancelled_   = 0;
};

// The greedy loop over scripted logits, for tests: logits[frame][k] is the
// row for the k-th pick on a frame (the last row repeats). Blank is id
// n_pieces. Appends the emitted ids to `out`.
void boost_simulate(const BoostTable & table,
                    int                n_classes,
                    const float *      logits,
                    int                n_frames,
                    int                n_rows,
                    std::vector<int> & out);

}  // namespace transcribe::parakeet
