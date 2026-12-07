// arch/parakeet/boost.cpp - word boosting for the greedy transducer decode.
//
// LOCAL PATCH (stt-server, not upstream transcribe.cpp 0.2.3). See boost.h.

#include "boost.h"

#include <algorithm>
#include <cctype>
#include <limits>
#include <unordered_map>

namespace transcribe::parakeet {

namespace {

// SentencePiece word-start marker U+2581.
const char   kWordStart[]  = "\xE2\x96\x81";
const size_t kWordStartLen = 3;

// A pushed word is given up when it has not ended within this many encoder
// frames (80 ms each on the 0.6b models) or picks.
const int kMaxPushedFrames = 48;
const int kMaxPushedPicks  = 96;

bool starts_word(const std::string & piece) {
    return piece.compare(0, kWordStartLen, kWordStart) == 0;
}

bool is_special(const std::string & piece) {
    return piece.size() > 2 && piece.front() == '<' && piece.back() == '>';
}

bool is_ascii_space(char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r';
}

// "  New   Relic " -> "▁New▁Relic"; "" when there is no word.
std::string normalize_word(const char * raw) {
    std::string out;
    if (raw == nullptr) {
        return out;
    }
    bool gap = true;
    for (const char * p = raw; *p != '\0'; ++p) {
        if (is_ascii_space(*p)) {
            gap = true;
            continue;
        }
        if (gap) {
            out.append(kWordStart);
            gap = false;
        }
        out.push_back(*p);
    }
    return out;
}

bool is_utf8_continuation(char c) {
    return (static_cast<unsigned char>(c) & 0xC0) == 0x80;
}

}  // namespace

void BoostTable::build(const std::vector<std::string> & pieces,
                       const char * const *             words,
                       int                              n_words,
                       float                            weight) {
    weight_ = weight;
    words_.clear();
    next_.clear();
    starts_.clear();
    boundary_.assign(pieces.size(), false);
    if (words == nullptr || n_words <= 0 || !(weight > 0.0f)) {
        return;
    }

    std::unordered_map<std::string, int32_t> by_piece;
    by_piece.reserve(pieces.size());
    size_t longest = 0;
    for (size_t id = 0; id < pieces.size(); ++id) {
        const std::string & p = pieces[id];
        if (p.empty()) {
            continue;
        }
        const unsigned char c0 = static_cast<unsigned char>(p[0]);
        boundary_[id]          = starts_word(p) || (c0 < 0x80 && std::isalnum(c0) == 0);
        if (is_special(p)) {
            continue;
        }
        by_piece.emplace(p, static_cast<int32_t>(id));
        longest = std::max(longest, p.size());
    }

    for (int i = 0; i < n_words; ++i) {
        std::string word = normalize_word(words[i]);
        if (word.empty() || std::find(words_.begin(), words_.end(), word) != words_.end()) {
            continue;
        }
        const size_t len = word.size();
        // A word written lower case may open a sentence: its first letter
        // (the byte after the marker) also matches upper case.
        const bool flex = len > kWordStartLen && std::islower(static_cast<unsigned char>(word[kWordStartLen])) != 0;

        std::vector<std::vector<Step>> next(len);
        const int32_t                  w = static_cast<int32_t>(words_.size());
        for (size_t from = 0; from < len; ++from) {
            if (is_utf8_continuation(word[from])) {
                continue;
            }
            const size_t most = std::min(longest, len - from);
            for (size_t n = 1; n <= most; ++n) {
                std::string sub = word.substr(from, n);
                auto        hit = by_piece.find(sub);
                if (hit != by_piece.end()) {
                    next[from].push_back({ hit->second, w, static_cast<int32_t>(from + n) });
                }
                if (flex && from <= kWordStartLen && kWordStartLen < from + n) {
                    char & c = sub[kWordStartLen - from];
                    c        = static_cast<char>(std::toupper(static_cast<unsigned char>(c)));
                    hit      = by_piece.find(sub);
                    if (hit != by_piece.end()) {
                        next[from].push_back({ hit->second, w, static_cast<int32_t>(from + n) });
                    }
                }
            }
        }

        // Keep only steps that can still reach the end of the word.
        std::vector<char> reach(len + 1, 0);
        reach[len] = 1;
        for (size_t from = len; from-- > 0;) {
            auto & steps = next[from];
            steps.erase(std::remove_if(steps.begin(), steps.end(),
                                       [&](const Step & s) { return reach[static_cast<size_t>(s.to)] == 0; }),
                        steps.end());
            reach[from] = steps.empty() ? 0 : 1;
        }
        if (reach[0] == 0) {
            continue;  // cannot be spelled with this model's pieces
        }
        starts_.insert(starts_.end(), next[0].begin(), next[0].end());
        words_.push_back(std::move(word));
        next_.push_back(std::move(next));
    }
}

BoostTracker::BoostTracker(const BoostTable & table, int blank_id, int n_frames)
    : t_(table), blank_(blank_id), budget_(2 * std::max(n_frames, 0) + 64), off_(table.empty()) {}

bool BoostTracker::advance(const std::vector<At> * from, int id, std::vector<At> & out) const {
    out.clear();
    bool       ended = false;
    const auto take  = [&](const BoostTable::Step & s) {
        if (s.id != id) {
            return;
        }
        if (s.to == t_.word_len(s.word)) {
            ended = true;
        } else {
            out.push_back({ s.word, s.to });
        }
    };
    if (from == nullptr) {
        for (const auto & s : t_.starts()) {
            take(s);
        }
    } else {
        for (const At & a : *from) {
            for (const auto & s : t_.steps(a.word, a.at)) {
                take(s);
            }
        }
    }
    return ended;
}

// Give up the words being spelled. True when picks were pushed, i.e. the
// decoder has to go back to its snapshot.
bool BoostTracker::cancel() {
    active_.clear();
    ended_ = false;
    if (!pushed_) {
        return false;
    }
    pushed_      = false;
    quiet_frame_ = pushed_frame_;
    budget_ -= pushed_picks_;
    if (budget_ < 0) {
        off_ = true;
    }
    ++n_cancelled_;
    return true;
}

// The spelled word stands; its snapshot is no longer needed.
void BoostTracker::keep() {
    if (pushed_) {
        ++n_kept_;
        pushed_ = false;
    }
    active_.clear();
    ended_ = false;
}

BoostPick BoostTracker::decide(const float * logits, int n, int plain, int frame) {
    BoostPick pick;
    pick.token = plain;
    if (off_) {
        return pick;
    }
    const auto rollback = [&]() {
        pick.action = BoostPick::Action::Rollback;
        return pick;
    };

    if (pushed_) {
        ++pushed_picks_;
        if (frame - pushed_frame_ > kMaxPushedFrames || pushed_picks_ > kMaxPushedPicks) {
            if (ended_) {
                keep();
            } else {
                cancel();
                return rollback();
            }
        }
    }

    // The best piece that continues a word being spelled, and the best that
    // opens one.
    struct Best {
        int   id = -1;
        float v  = -std::numeric_limits<float>::infinity();
    };
    Best       next;
    Best       open;
    const auto offer = [&](Best & best, const BoostTable::Step & s) {
        if (s.id < n && s.id != blank_ && logits[s.id] > best.v) {
            best.v  = logits[s.id];
            best.id = s.id;
        }
    };
    for (const At & a : active_) {
        for (const auto & s : t_.steps(a.word, a.at)) {
            offer(next, s);
        }
    }
    if (active_.empty() || ended_) {
        for (const auto & s : t_.starts()) {
            offer(open, s);
        }
    }

    // A piece is pushed when the bonus lifts it over the plain pick. A word
    // is only opened in place of another piece, never in place of the blank:
    // a misheard word is a spoken one, and a bonus over silence writes words
    // nobody said.
    int chosen = plain;
    if (frame != quiet_frame_) {
        const float bar       = logits[plain] - t_.weight();
        const bool  take_next = next.id >= 0 && next.id != plain && next.v > bar;
        const bool  take_open = open.id >= 0 && open.id != plain && open.v > bar && plain != blank_;
        if (take_next && (!take_open || next.v >= open.v)) {
            chosen = next.id;
        } else if (take_open) {
            chosen = open.id;
        }
    }
    if (chosen == blank_) {
        return pick;  // time passes; the words being spelled stay
    }
    pick.token = chosen;

    const auto push = [&]() {
        pick.snapshot = true;
        pushed_       = true;
        pushed_frame_ = frame;
        pushed_picks_ = 0;
    };

    if (!active_.empty()) {
        const bool ended = advance(&active_, chosen, scratch_);
        if (ended || !scratch_.empty()) {
            if (chosen != plain && !pushed_) {
                push();
            }
            active_.swap(scratch_);
            ended_ = ended;
            return pick;
        }
    }

    // `chosen` continues no word.
    if (ended_ && t_.is_boundary(chosen)) {
        keep();
    } else if (cancel()) {
        return rollback();
    }

    // It may open one.
    const bool ended = advance(nullptr, chosen, scratch_);
    if (ended || !scratch_.empty()) {
        if (chosen != plain) {
            push();
        }
        active_.swap(scratch_);
        ended_ = ended;
    }
    return pick;
}

bool BoostTracker::rollback_at_end() {
    if (!pushed_) {
        return false;
    }
    if (ended_) {
        keep();
        return false;
    }
    cancel();
    return true;
}

void boost_simulate(const BoostTable & table,
                    int                n_classes,
                    const float *      logits,
                    int                n_frames,
                    int                n_rows,
                    std::vector<int> & out) {
    const int    blank = n_classes - 1;
    BoostTracker tracker(table, blank, n_frames);

    struct Snapshot {
        int    frame = 0;
        int    k     = 0;
        size_t n_out = 0;
    };
    Snapshot     saved;
    int          frame = 0;
    int          k     = 0;  // picks taken on this frame
    const size_t base  = out.size();
    const auto   restore = [&]() {
        frame = saved.frame;
        k     = saved.k;
        out.resize(base + saved.n_out);
    };

    const int max_iters = 64 * (n_frames + 16);
    for (int iter = 0; iter < max_iters; ++iter) {
        if (frame >= n_frames) {
            if (tracker.rollback_at_end()) {
                restore();
                continue;
            }
            break;
        }
        const int     r   = std::min(k, n_rows - 1);
        const float * row = logits + (static_cast<size_t>(frame) * static_cast<size_t>(n_rows) + static_cast<size_t>(r)) *
                                         static_cast<size_t>(n_classes);
        int plain = 0;
        for (int i = 1; i < n_classes; ++i) {
            if (row[i] > row[plain]) {
                plain = i;
            }
        }
        const BoostPick pick = tracker.decide(row, n_classes, plain, frame);
        if (pick.action == BoostPick::Action::Rollback) {
            restore();
            continue;
        }
        if (pick.snapshot) {
            saved.frame = frame;
            saved.k     = k;
            saved.n_out = out.size() - base;
        }
        if (pick.token == blank) {
            ++frame;
            k = 0;
        } else {
            out.push_back(pick.token);
            if (++k >= 10) {
                ++frame;
                k = 0;
            }
        }
    }
}

}  // namespace transcribe::parakeet
