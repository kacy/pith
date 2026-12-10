// search_index: c++20 counterpart of bench/search_index.pith.
//
// in-memory inverted index and bm25 top-10 ranked query engine using only the
// c++ standard library. generates the identical deterministic corpus, builds
// and seals the same columnar segment, and executes identical conjunctive AND
// and disjunctive OR queries (single-threaded or shared read-only via
// std::thread), producing the exact same checksum.
//
// build: c++ -O2 -std=c++20 -o bench/search_index_cpp bench/search_index.cpp
// run:   ./bench/search_index_cpp <single|parallel> <docs> <queries> [workers]

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <string>
#include <string_view>
#include <thread>
#include <unordered_map>
#include <utility>
#include <vector>

struct StringHash {
    using is_transparent = void;
    std::size_t operator()(std::string_view sv) const noexcept {
        return std::hash<std::string_view>{}(sv);
    }
    std::size_t operator()(const std::string& s) const noexcept {
        return std::hash<std::string_view>{}(s);
    }
};

struct SearchIndex {
    std::size_t total_postings = 0;
    std::vector<std::string> vocab;
    std::unordered_map<std::string, std::size_t, StringHash, std::equal_to<>> vocab_id;
    std::vector<double> term_idf;
    std::vector<double> doc_norm;
    std::vector<std::size_t> posting_off;
    std::vector<std::size_t> posting_docs;
    std::vector<std::size_t> posting_tfs;
};

struct WorkerResult {
    int64_t checksum = 0;
    int64_t hits = 0;
};

static inline int64_t lcg_next(int64_t state) {
    return (state * 1103515245LL + 12345LL) % 2147483648LL;
}

static std::vector<std::string> build_vocab() {
    static const char* prefixes[32] = {
        "net", "auth", "tls", "cache", "rpc", "sql", "http", "json",
        "raft", "shard", "queue", "trace", "metric", "worker", "pool", "proxy",
        "disk", "page", "heap", "lock", "ring", "pipe", "sync", "blob",
        "cert", "hash", "sort", "tree", "grid", "wire", "mesh", "node",
    };
    static const char* suffixes[64] = {
        "read", "write", "scan", "seek", "send", "recv", "bind", "dial",
        "open", "drop", "free", "grow", "trim", "pack", "push", "pull",
        "load", "save", "ping", "poll", "wake", "park", "wait", "join",
        "fork", "step", "loop", "skip", "find", "keep", "copy", "move",
        "swap", "sort", "rank", "score", "hash", "sign", "seal", "mask",
        "wrap", "call", "emit", "pass", "fail", "warn", "info", "stat",
        "flag", "mode", "path", "port", "host", "zone", "tier", "slot",
        "head", "tail", "root", "leaf", "edge", "link", "span", "view",
    };
    std::vector<std::string> vocab;
    vocab.reserve(2048);
    for (int p = 0; p < 32; ++p) {
        for (int s = 0; s < 64; ++s) {
            std::string w(prefixes[p]);
            w += suffixes[s];
            vocab.push_back(std::move(w));
        }
    }
    return vocab;
}

static std::vector<std::string> build_vocab_cap(const std::vector<std::string>& vocab) {
    std::vector<std::string> out;
    out.reserve(vocab.size());
    for (const auto& w : vocab) {
        std::string c = w;
        c[0] = static_cast<char>(c[0] - 32);
        out.push_back(std::move(c));
    }
    return out;
}

static std::vector<std::string> generate_docs(
    std::size_t num_docs,
    const std::vector<std::string>& vocab,
    const std::vector<std::string>& vocab_cap
) {
    std::vector<std::string> docs;
    docs.reserve(num_docs);
    std::string buf;
    buf.reserve(640);
    int64_t state = 20261210LL;
    for (std::size_t doc_id = 0; doc_id < num_docs; ++doc_id) {
        buf.clear();
        state = lcg_next(state);
        std::size_t word_count = 36 + static_cast<std::size_t>((state / 256) % 28);
        for (std::size_t w = 0; w < word_count; ++w) {
            if (w > 0) {
                switch ((w + doc_id) % 5) {
                    case 0: buf.push_back(' '); break;
                    case 1: buf.append(", "); break;
                    case 2: buf.append(": "); break;
                    case 3: buf.push_back('/'); break;
                    default: buf.push_back('-'); break;
                }
            }
            state = lcg_next(state);
            int64_t r = (state / 256) % 100;
            state = lcg_next(state);
            std::size_t v = static_cast<std::size_t>(state / 256);
            std::size_t tidx = 0;
            if (r < 35) {
                tidx = v % 32;
            } else if (r < 75) {
                tidx = 32 + (v % 256);
            } else {
                tidx = 288 + (v % 1760);
            }
            if ((w + doc_id) % 5 == 0) {
                buf.append(vocab_cap[tidx]);
            } else {
                buf.append(vocab[tidx]);
            }
            if (w % 11 == 5) {
                buf.append(" x");
            }
        }
        docs.push_back(buf);
    }
    return docs;
}

static void add_token(
    std::string_view tok,
    std::size_t doc_id,
    std::unordered_map<std::string, std::size_t, StringHash, std::equal_to<>>& vocab_id,
    std::vector<std::vector<std::size_t>>& term_docs,
    std::vector<std::vector<std::size_t>>& term_tfs
) {
    auto it = vocab_id.find(tok);
    if (it != vocab_id.end()) {
        std::size_t tid = it->second;
        auto& dlist = term_docs[tid];
        auto& tlist = term_tfs[tid];
        if (!dlist.empty() && dlist.back() == doc_id) {
            tlist.back() += 1;
        } else {
            dlist.push_back(doc_id);
            tlist.push_back(1);
        }
    } else {
        std::size_t tid = term_docs.size();
        vocab_id.emplace(std::string(tok), tid);
        term_docs.push_back({doc_id});
        term_tfs.push_back({1});
    }
}

static SearchIndex build_index(const std::vector<std::string>& docs, std::vector<std::string> vocab) {
    SearchIndex idx;
    idx.vocab = std::move(vocab);
    idx.vocab_id.reserve(4096);
    std::vector<std::vector<std::size_t>> term_docs;
    std::vector<std::vector<std::size_t>> term_tfs;
    term_docs.reserve(2048);
    term_tfs.reserve(2048);
    std::vector<std::size_t> doc_len;
    doc_len.reserve(docs.size());
    std::size_t total_tokens = 0;
    std::string tok_buf;
    tok_buf.reserve(32);

    for (std::size_t doc_id = 0; doc_id < docs.size(); ++doc_id) {
        const std::string& doc = docs[doc_id];
        const std::size_t n = doc.size();
        std::size_t dlen = 0;
        std::size_t tok_start = 0;
        bool in_tok = false;
        bool has_upper = false;
        for (std::size_t i = 0; i < n; ++i) {
            unsigned char b = static_cast<unsigned char>(doc[i]);
            bool is_lower = (b >= 'a' && b <= 'z');
            bool is_upper = (b >= 'A' && b <= 'Z');
            bool is_digit = (b >= '0' && b <= '9');
            if (is_lower || is_upper || is_digit) {
                if (!in_tok) {
                    tok_start = i;
                    in_tok = true;
                    has_upper = is_upper;
                } else if (is_upper) {
                    has_upper = true;
                }
            } else if (in_tok) {
                if (i - tok_start >= 2) {
                    ++dlen;
                    if (!has_upper) {
                        add_token(std::string_view(doc).substr(tok_start, i - tok_start), doc_id, idx.vocab_id, term_docs, term_tfs);
                    } else {
                        tok_buf.clear();
                        for (std::size_t k = tok_start; k < i; ++k) {
                            unsigned char c = static_cast<unsigned char>(doc[k]);
                            if (c >= 'A' && c <= 'Z') c = static_cast<unsigned char>(c + 32);
                            tok_buf.push_back(static_cast<char>(c));
                        }
                        add_token(tok_buf, doc_id, idx.vocab_id, term_docs, term_tfs);
                    }
                }
                in_tok = false;
                has_upper = false;
            }
        }
        if (in_tok && n - tok_start >= 2) {
            ++dlen;
            if (!has_upper) {
                add_token(std::string_view(doc).substr(tok_start, n - tok_start), doc_id, idx.vocab_id, term_docs, term_tfs);
            } else {
                tok_buf.clear();
                for (std::size_t k = tok_start; k < n; ++k) {
                    unsigned char c = static_cast<unsigned char>(doc[k]);
                    if (c >= 'A' && c <= 'Z') c = static_cast<unsigned char>(c + 32);
                    tok_buf.push_back(static_cast<char>(c));
                }
                add_token(tok_buf, doc_id, idx.vocab_id, term_docs, term_tfs);
            }
        }
        doc_len.push_back(dlen);
        total_tokens += dlen;
    }

    const std::size_t num_docs = docs.size();
    const double k1 = 1.2;
    const double b_param = 0.75;
    const double avg_dl = static_cast<double>(total_tokens) / static_cast<double>(num_docs);
    idx.doc_norm.reserve(num_docs);
    for (std::size_t d = 0; d < num_docs; ++d) {
        idx.doc_norm.push_back(k1 * (1.0 - b_param + b_param * (static_cast<double>(doc_len[d]) / avg_dl)));
    }

    const std::size_t num_terms = term_docs.size();
    std::size_t total_postings = 0;
    for (const auto& v : term_docs) total_postings += v.size();
    idx.total_postings = total_postings;
    idx.term_idf.reserve(num_terms);
    idx.posting_off.reserve(num_terms + 1);
    idx.posting_docs.reserve(total_postings);
    idx.posting_tfs.reserve(total_postings);
    idx.posting_off.push_back(0);
    for (std::size_t tid = 0; tid < num_terms; ++tid) {
        const std::size_t df = term_docs[tid].size();
        const double raw_idf = std::log((static_cast<double>(num_docs - df) + 0.5) / (static_cast<double>(df) + 0.5) + 1.0);
        const double idf = static_cast<double>(static_cast<int64_t>(raw_idf * 1000000.0 + 0.5)) / 1000000.0;
        idx.term_idf.push_back(idf);
        idx.posting_docs.insert(idx.posting_docs.end(), term_docs[tid].begin(), term_docs[tid].end());
        idx.posting_tfs.insert(idx.posting_tfs.end(), term_tfs[tid].begin(), term_tfs[tid].end());
        idx.posting_off.push_back(idx.posting_docs.size());
    }

    return idx;
}

static inline bool hit_worse(double score_a, std::size_t doc_a, double score_b, std::size_t doc_b) {
    if (score_a < score_b) return true;
    if (score_a > score_b) return false;
    return doc_a > doc_b;
}

static inline std::size_t heap_push_top10(
    std::array<std::size_t, 10>& heap_docs,
    std::array<double, 10>& heap_scores,
    std::size_t hlen,
    std::size_t doc_id,
    double score
) {
    if (hlen < 10) {
        heap_docs[hlen] = doc_id;
        heap_scores[hlen] = score;
        std::size_t idx = hlen;
        while (idx > 0) {
            std::size_t parent = (idx - 1) / 2;
            if (hit_worse(heap_scores[idx], heap_docs[idx], heap_scores[parent], heap_docs[parent])) {
                std::swap(heap_docs[parent], heap_docs[idx]);
                std::swap(heap_scores[parent], heap_scores[idx]);
                idx = parent;
            } else {
                break;
            }
        }
        return hlen + 1;
    }
    if (!hit_worse(heap_scores[0], heap_docs[0], score, doc_id)) {
        return hlen;
    }
    heap_docs[0] = doc_id;
    heap_scores[0] = score;
    std::size_t idx = 0;
    while (true) {
        std::size_t left = idx * 2 + 1;
        if (left >= 10) break;
        std::size_t smallest = left;
        std::size_t right = left + 1;
        if (right < 10 && hit_worse(heap_scores[right], heap_docs[right], heap_scores[left], heap_docs[left])) {
            smallest = right;
        }
        if (hit_worse(heap_scores[smallest], heap_docs[smallest], heap_scores[idx], heap_docs[idx])) {
            std::swap(heap_docs[idx], heap_docs[smallest]);
            std::swap(heap_scores[idx], heap_scores[smallest]);
            idx = smallest;
        } else {
            break;
        }
    }
    return hlen;
}

static int64_t fold_top_hits(
    std::size_t qid,
    std::array<std::size_t, 10>& heap_docs,
    std::array<double, 10>& heap_scores,
    std::size_t hlen
) {
    for (std::size_t i = 1; i < hlen; ++i) {
        std::size_t kd = heap_docs[i];
        double ks = heap_scores[i];
        std::size_t j = i;
        while (j > 0 && hit_worse(heap_scores[j - 1], heap_docs[j - 1], ks, kd)) {
            heap_docs[j] = heap_docs[j - 1];
            heap_scores[j] = heap_scores[j - 1];
            --j;
        }
        heap_docs[j] = kd;
        heap_scores[j] = ks;
    }
    int64_t qh = (static_cast<int64_t>(qid) + 1) % 1000000007LL;
    for (std::size_t r = 0; r < hlen; ++r) {
        int64_t qscore = static_cast<int64_t>(heap_scores[r] * 10000.0 + 0.5);
        qh = (qh * 31LL + static_cast<int64_t>(heap_docs[r]) * 17LL + qscore) % 1000000007LL;
    }
    return qh;
}

static WorkerResult run_query_range(const SearchIndex& idx, std::size_t q_start, std::size_t q_end) {
    const auto& p_off = idx.posting_off;
    const auto& p_docs = idx.posting_docs;
    const auto& p_tfs = idx.posting_tfs;
    const auto& t_idf = idx.term_idf;
    const auto& d_norm = idx.doc_norm;
    const auto& vocab = idx.vocab;
    const auto& vocab_id = idx.vocab_id;
    const double k1_plus_1 = 2.2;

    std::array<std::size_t, 10> heap_docs{};
    std::array<double, 10> heap_scores{};
    int64_t checksum = 0;
    int64_t total_hits = 0;

    for (std::size_t qid = q_start; qid < q_end; ++qid) {
        int64_t qs = lcg_next((static_cast<int64_t>(qid) * 265443LL + 13579LL) % 2147483648LL);
        qs = lcg_next(qs);
        std::size_t hlen = 0;

        if (qid % 2 == 0) {
            std::size_t w0 = static_cast<std::size_t>((qs / 256) % 288);
            qs = lcg_next(qs);
            std::size_t w1 = 32 + static_cast<std::size_t>((qs / 256) % 256);
            if (w1 == w0) w1 = 32 + ((w1 - 31) % 256);
            bool three = (qid / 2) % 2 == 0;
            std::size_t w2 = 0;
            if (three) {
                qs = lcg_next(qs);
                w2 = static_cast<std::size_t>((qs / 256) % 288);
                if (w2 == w0 || w2 == w1) {
                    w2 = (w2 + 7) % 288;
                    if (w2 == w0 || w2 == w1) w2 = (w2 + 13) % 288;
                }
            }
            std::string_view term0 = (qid % 20 == 18) ? std::string_view("zxqmissing") : std::string_view(vocab[w0]);
            auto it0 = vocab_id.find(term0);
            if (it0 != vocab_id.end()) {
                auto it1 = vocab_id.find(vocab[w1]);
                if (it1 != vocab_id.end()) {
                    std::size_t t0 = it0->second;
                    std::size_t t1 = it1->second;
                    std::size_t s0 = p_off[t0], e0 = p_off[t0 + 1];
                    double idf0 = t_idf[t0];
                    std::size_t s1 = p_off[t1], e1 = p_off[t1 + 1];
                    double idf1 = t_idf[t1];

                    if (!three) {
                        if (e1 - s1 < e0 - s0) {
                            std::swap(s0, s1);
                            std::swap(e0, e1);
                            std::swap(idf0, idf1);
                        }
                        std::size_t i0 = s0, i1 = s1;
                        while (i0 < e0 && i1 < e1) {
                            std::size_t d0 = p_docs[i0];
                            std::size_t d1 = p_docs[i1];
                            if (d0 == d1) {
                                double dn = d_norm[d0];
                                double tf0 = static_cast<double>(p_tfs[i0]);
                                double tf1 = static_cast<double>(p_tfs[i1]);
                                double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn) +
                                            idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                                hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                                ++i0;
                                ++i1;
                            } else if (d0 < d1) {
                                ++i0;
                            } else {
                                ++i1;
                            }
                        }
                    } else {
                        auto it2 = vocab_id.find(vocab[w2]);
                        if (it2 != vocab_id.end()) {
                            std::size_t t2 = it2->second;
                            std::size_t s2 = p_off[t2], e2 = p_off[t2 + 1];
                            double idf2 = t_idf[t2];
                            if (e1 - s1 < e0 - s0) {
                                std::swap(s0, s1); std::swap(e0, e1); std::swap(idf0, idf1);
                            }
                            if (e2 - s2 < e1 - s1) {
                                std::swap(s1, s2); std::swap(e1, e2); std::swap(idf1, idf2);
                            }
                            if (e1 - s1 < e0 - s0) {
                                std::swap(s0, s1); std::swap(e0, e1); std::swap(idf0, idf1);
                            }
                            std::size_t i0 = s0, i1 = s1, i2 = s2;
                            while (i0 < e0 && i1 < e1 && i2 < e2) {
                                std::size_t d0 = p_docs[i0];
                                std::size_t d1 = p_docs[i1];
                                std::size_t d2 = p_docs[i2];
                                if (d0 == d1 && d1 == d2) {
                                    double dn = d_norm[d0];
                                    double tf0 = static_cast<double>(p_tfs[i0]);
                                    double tf1 = static_cast<double>(p_tfs[i1]);
                                    double tf2 = static_cast<double>(p_tfs[i2]);
                                    double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn) +
                                                idf1 * (tf1 * k1_plus_1) / (tf1 + dn) +
                                                idf2 * (tf2 * k1_plus_1) / (tf2 + dn);
                                    hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                                    ++i0; ++i1; ++i2;
                                } else {
                                    std::size_t mx = std::max({d0, d1, d2});
                                    while (i0 < e0 && p_docs[i0] < mx) ++i0;
                                    while (i1 < e1 && p_docs[i1] < mx) ++i1;
                                    while (i2 < e2 && p_docs[i2] < mx) ++i2;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            std::size_t w0 = 32 + static_cast<std::size_t>((qs / 256) % 256);
            qs = lcg_next(qs);
            std::size_t w1 = 288 + static_cast<std::size_t>((qs / 256) % 1760);
            std::string_view term0 = (qid % 20 == 19) ? std::string_view("zxqmissing") : std::string_view(vocab[w0]);
            auto it0 = vocab_id.find(term0);
            auto it1 = vocab_id.find(vocab[w1]);
            bool ok0 = (it0 != vocab_id.end());
            bool ok1 = (it1 != vocab_id.end());
            if (ok0 && ok1) {
                std::size_t t0 = it0->second, t1 = it1->second;
                std::size_t i0 = p_off[t0], e0 = p_off[t0 + 1];
                double idf0 = t_idf[t0];
                std::size_t i1 = p_off[t1], e1 = p_off[t1 + 1];
                double idf1 = t_idf[t1];
                while (i0 < e0 && i1 < e1) {
                    std::size_t d0 = p_docs[i0];
                    std::size_t d1 = p_docs[i1];
                    if (d0 == d1) {
                        double dn = d_norm[d0];
                        double tf0 = static_cast<double>(p_tfs[i0]);
                        double tf1 = static_cast<double>(p_tfs[i1]);
                        double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn) +
                                    idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                        hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                        ++i0; ++i1;
                    } else if (d0 < d1) {
                        double dn = d_norm[d0];
                        double tf0 = static_cast<double>(p_tfs[i0]);
                        double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                        hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                        ++i0;
                    } else {
                        double dn = d_norm[d1];
                        double tf1 = static_cast<double>(p_tfs[i1]);
                        double sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                        hlen = heap_push_top10(heap_docs, heap_scores, hlen, d1, sc);
                        ++i1;
                    }
                }
                while (i0 < e0) {
                    std::size_t d0 = p_docs[i0];
                    double dn = d_norm[d0];
                    double tf0 = static_cast<double>(p_tfs[i0]);
                    double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                    hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                    ++i0;
                }
                while (i1 < e1) {
                    std::size_t d1 = p_docs[i1];
                    double dn = d_norm[d1];
                    double tf1 = static_cast<double>(p_tfs[i1]);
                    double sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                    hlen = heap_push_top10(heap_docs, heap_scores, hlen, d1, sc);
                    ++i1;
                }
            } else if (ok0) {
                std::size_t t0 = it0->second;
                std::size_t i0 = p_off[t0], e0 = p_off[t0 + 1];
                double idf0 = t_idf[t0];
                while (i0 < e0) {
                    std::size_t d0 = p_docs[i0];
                    double dn = d_norm[d0];
                    double tf0 = static_cast<double>(p_tfs[i0]);
                    double sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                    hlen = heap_push_top10(heap_docs, heap_scores, hlen, d0, sc);
                    ++i0;
                }
            } else if (ok1) {
                std::size_t t1 = it1->second;
                std::size_t i1 = p_off[t1], e1 = p_off[t1 + 1];
                double idf1 = t_idf[t1];
                while (i1 < e1) {
                    std::size_t d1 = p_docs[i1];
                    double dn = d_norm[d1];
                    double tf1 = static_cast<double>(p_tfs[i1]);
                    double sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                    hlen = heap_push_top10(heap_docs, heap_scores, hlen, d1, sc);
                    ++i1;
                }
            }
        }

        int64_t qh = fold_top_hits(qid, heap_docs, heap_scores, hlen);
        checksum = (checksum + qh) % 1000000007LL;
        total_hits += static_cast<int64_t>(hlen);
    }

    return WorkerResult{checksum, total_hits};
}

int main(int argc, char** argv) {
    std::string mode = (argc > 1) ? argv[1] : "single";
    std::size_t num_docs = (argc > 2 && std::atoi(argv[2]) > 0) ? static_cast<std::size_t>(std::atoi(argv[2])) : 40000;
    std::size_t num_queries = (argc > 3 && std::atoi(argv[3]) > 0) ? static_cast<std::size_t>(std::atoi(argv[3])) : 12000;
    std::size_t workers = (argc > 4 && std::atoi(argv[4]) > 0) ? static_cast<std::size_t>(std::atoi(argv[4])) : 16;

    using clock = std::chrono::steady_clock;
    auto ms = [](clock::time_point a, clock::time_point b) {
        return std::chrono::duration_cast<std::chrono::milliseconds>(b - a).count();
    };

    auto t0 = clock::now();
    auto vocab = build_vocab();
    auto vocab_cap = build_vocab_cap(vocab);
    auto docs = generate_docs(num_docs, vocab, vocab_cap);
    auto t1 = clock::now();
    auto idx = build_index(docs, std::move(vocab));
    auto t2 = clock::now();

    int64_t checksum = 0;
    int64_t total_hits = 0;
    std::size_t eff_workers = 1;
    if (mode == "parallel" && workers > 1) {
        eff_workers = workers;
        std::vector<WorkerResult> results(workers);
        std::vector<std::thread> threads;
        threads.reserve(workers);
        for (std::size_t w = 0; w < workers; ++w) {
            std::size_t q_start = (w * num_queries) / workers;
            std::size_t q_end = ((w + 1) * num_queries) / workers;
            threads.emplace_back([&, w, q_start, q_end]() {
                results[w] = run_query_range(idx, q_start, q_end);
            });
        }
        for (auto& th : threads) th.join();
        for (const auto& r : results) {
            checksum = (checksum + r.checksum) % 1000000007LL;
            total_hits += r.hits;
        }
    } else {
        auto res = run_query_range(idx, 0, num_queries);
        checksum = res.checksum;
        total_hits = res.hits;
    }

    auto t3 = clock::now();
    std::cout << "search_index mode=" << mode
              << " docs=" << num_docs
              << " queries=" << num_queries
              << " workers=" << eff_workers
              << " vocab=" << idx.term_idf.size()
              << " postings=" << idx.total_postings
              << " hits=" << total_hits
              << " gen_ms=" << ms(t0, t1)
              << " index_ms=" << ms(t1, t2)
              << " query_ms=" << ms(t2, t3)
              << " total_ms=" << ms(t0, t3)
              << " checksum=" << checksum
              << "\n";
    return 0;
}
