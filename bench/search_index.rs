// search_index: rust counterpart of bench/search_index.pith.
//
// in-memory inverted index and bm25 top-10 ranked query engine using only the
// rust standard library (zero external crates). generates the identical
// deterministic corpus, builds and seals the same columnar segment, and
// executes identical conjunctive AND and disjunctive OR queries
// (single-threaded or shared read-only via std::thread::scope), producing the
// exact same checksum.
//
// build: rustc -O -o bench/search_index_rust bench/search_index.rs
// run:   ./bench/search_index_rust <single|parallel> <docs> <queries> [workers]

use std::collections::HashMap;
use std::env;
use std::thread;
use std::time::Instant;

struct SearchIndex {
    total_postings: usize,
    vocab: Vec<String>,
    vocab_id: HashMap<String, usize>,
    term_idf: Vec<f64>,
    doc_norm: Vec<f64>,
    posting_off: Vec<usize>,
    posting_docs: Vec<usize>,
    posting_tfs: Vec<usize>,
}

struct WorkerResult {
    checksum: i64,
    hits: i64,
}

fn arg_text(i: usize, fallback: &str) -> String {
    env::args().nth(i).unwrap_or_else(|| fallback.to_string())
}

fn arg_int(i: usize, fallback: usize) -> usize {
    arg_text(i, "")
        .parse::<usize>()
        .ok()
        .filter(|&v| v > 0)
        .unwrap_or(fallback)
}

#[inline]
fn lcg_next(state: i64) -> i64 {
    (state * 1103515245 + 12345) % 2147483648
}

fn build_vocab() -> Vec<String> {
    let prefixes = [
        "net", "auth", "tls", "cache", "rpc", "sql", "http", "json",
        "raft", "shard", "queue", "trace", "metric", "worker", "pool", "proxy",
        "disk", "page", "heap", "lock", "ring", "pipe", "sync", "blob",
        "cert", "hash", "sort", "tree", "grid", "wire", "mesh", "node",
    ];
    let suffixes = [
        "read", "write", "scan", "seek", "send", "recv", "bind", "dial",
        "open", "drop", "free", "grow", "trim", "pack", "push", "pull",
        "load", "save", "ping", "poll", "wake", "park", "wait", "join",
        "fork", "step", "loop", "skip", "find", "keep", "copy", "move",
        "swap", "sort", "rank", "score", "hash", "sign", "seal", "mask",
        "wrap", "call", "emit", "pass", "fail", "warn", "info", "stat",
        "flag", "mode", "path", "port", "host", "zone", "tier", "slot",
        "head", "tail", "root", "leaf", "edge", "link", "span", "view",
    ];
    let mut vocab = Vec::with_capacity(prefixes.len() * suffixes.len());
    for p in prefixes {
        for s in suffixes {
            let mut w = String::with_capacity(p.len() + s.len());
            w.push_str(p);
            w.push_str(s);
            vocab.push(w);
        }
    }
    vocab
}

fn build_vocab_cap(vocab: &[String]) -> Vec<String> {
    vocab
        .iter()
        .map(|w| {
            let mut out = String::with_capacity(w.len());
            let b = w.as_bytes();
            out.push((b[0] - 32) as char);
            out.push_str(&w[1..]);
            out
        })
        .collect()
}

fn generate_docs(num_docs: usize, vocab: &[String], vocab_cap: &[String]) -> Vec<String> {
    let mut docs = Vec::with_capacity(num_docs);
    let mut buf = String::with_capacity(640);
    let mut state: i64 = 20261210;
    for doc_id in 0..num_docs {
        buf.clear();
        state = lcg_next(state);
        let word_count = 36 + ((state / 256) % 28) as usize;
        for w in 0..word_count {
            if w > 0 {
                match (w + doc_id) % 5 {
                    0 => buf.push(' '),
                    1 => buf.push_str(", "),
                    2 => buf.push_str(": "),
                    3 => buf.push('/'),
                    _ => buf.push('-'),
                }
            }
            state = lcg_next(state);
            let r = (state / 256) % 100;
            state = lcg_next(state);
            let v = (state / 256) as usize;
            let tidx = if r < 35 {
                v % 32
            } else if r < 75 {
                32 + (v % 256)
            } else {
                288 + (v % 1760)
            };
            if (w + doc_id) % 5 == 0 {
                buf.push_str(&vocab_cap[tidx]);
            } else {
                buf.push_str(&vocab[tidx]);
            }
            if w % 11 == 5 {
                buf.push_str(" x");
            }
        }
        docs.push(buf.clone());
    }
    docs
}

fn add_token(
    tok: &str,
    doc_id: usize,
    vocab_id: &mut HashMap<String, usize>,
    term_docs: &mut Vec<Vec<usize>>,
    term_tfs: &mut Vec<Vec<usize>>,
) {
    if let Some(&tid) = vocab_id.get(tok) {
        let dlist = &mut term_docs[tid];
        let tlist = &mut term_tfs[tid];
        if let Some(&last_doc) = dlist.last() {
            if last_doc == doc_id {
                *tlist.last_mut().unwrap() += 1;
                return;
            }
        }
        dlist.push(doc_id);
        tlist.push(1);
    } else {
        let tid = term_docs.len();
        vocab_id.insert(tok.to_string(), tid);
        term_docs.push(vec![doc_id]);
        term_tfs.push(vec![1]);
    }
}

fn build_index(docs: &[String], vocab: Vec<String>) -> SearchIndex {
    let mut vocab_id: HashMap<String, usize> = HashMap::with_capacity(2048);
    let mut term_docs: Vec<Vec<usize>> = Vec::with_capacity(2048);
    let mut term_tfs: Vec<Vec<usize>> = Vec::with_capacity(2048);
    let mut doc_len: Vec<usize> = Vec::with_capacity(docs.len());
    let mut total_tokens: usize = 0;
    let mut tok_buf = String::with_capacity(32);

    for (doc_id, doc) in docs.iter().enumerate() {
        let bytes = doc.as_bytes();
        let n = bytes.len();
        let mut dlen = 0usize;
        let mut tok_start = 0usize;
        let mut in_tok = false;
        let mut has_upper = false;
        for i in 0..n {
            let b = bytes[i];
            let is_lower = b.is_ascii_lowercase();
            let is_upper = b.is_ascii_uppercase();
            let is_digit = b.is_ascii_digit();
            if is_lower || is_upper || is_digit {
                if !in_tok {
                    tok_start = i;
                    in_tok = true;
                    has_upper = is_upper;
                } else if is_upper {
                    has_upper = true;
                }
            } else if in_tok {
                if i - tok_start >= 2 {
                    dlen += 1;
                    if !has_upper {
                        add_token(&doc[tok_start..i], doc_id, &mut vocab_id, &mut term_docs, &mut term_tfs);
                    } else {
                        tok_buf.clear();
                        for &c in &bytes[tok_start..i] {
                            tok_buf.push(c.to_ascii_lowercase() as char);
                        }
                        add_token(&tok_buf, doc_id, &mut vocab_id, &mut term_docs, &mut term_tfs);
                    }
                }
                in_tok = false;
                has_upper = false;
            }
        }
        if in_tok && n - tok_start >= 2 {
            dlen += 1;
            if !has_upper {
                add_token(&doc[tok_start..n], doc_id, &mut vocab_id, &mut term_docs, &mut term_tfs);
            } else {
                tok_buf.clear();
                for &c in &bytes[tok_start..n] {
                    tok_buf.push(c.to_ascii_lowercase() as char);
                }
                add_token(&tok_buf, doc_id, &mut vocab_id, &mut term_docs, &mut term_tfs);
            }
        }
        doc_len.push(dlen);
        total_tokens += dlen;
    }

    let num_docs = docs.len();
    let k1 = 1.2_f64;
    let b_param = 0.75_f64;
    let avg_dl = (total_tokens as f64) / (num_docs as f64);
    let mut doc_norm = Vec::with_capacity(num_docs);
    for &dl in &doc_len {
        doc_norm.push(k1 * (1.0 - b_param + b_param * ((dl as f64) / avg_dl)));
    }

    let num_terms = term_docs.len();
    let total_postings: usize = term_docs.iter().map(|v| v.len()).sum();
    let mut term_idf = Vec::with_capacity(num_terms);
    let mut posting_off = Vec::with_capacity(num_terms + 1);
    let mut posting_docs = Vec::with_capacity(total_postings);
    let mut posting_tfs = Vec::with_capacity(total_postings);
    posting_off.push(0);
    for tid in 0..num_terms {
        let df = term_docs[tid].len();
        let raw_idf = ((((num_docs - df) as f64) + 0.5) / ((df as f64) + 0.5) + 1.0).ln();
        let idf = (((raw_idf * 1000000.0 + 0.5) as i64) as f64) / 1000000.0;
        term_idf.push(idf);
        posting_docs.extend_from_slice(&term_docs[tid]);
        posting_tfs.extend_from_slice(&term_tfs[tid]);
        posting_off.push(posting_docs.len());
    }

    SearchIndex {
        total_postings,
        vocab,
        vocab_id,
        term_idf,
        doc_norm,
        posting_off,
        posting_docs,
        posting_tfs,
    }
}

#[inline]
fn hit_worse(score_a: f64, doc_a: usize, score_b: f64, doc_b: usize) -> bool {
    if score_a < score_b {
        true
    } else if score_a > score_b {
        false
    } else {
        doc_a > doc_b
    }
}

#[inline]
fn heap_push_top10(
    heap_docs: &mut [usize; 10],
    heap_scores: &mut [f64; 10],
    hlen: usize,
    doc_id: usize,
    score: f64,
) -> usize {
    if hlen < 10 {
        heap_docs[hlen] = doc_id;
        heap_scores[hlen] = score;
        let mut idx = hlen;
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if hit_worse(heap_scores[idx], heap_docs[idx], heap_scores[parent], heap_docs[parent]) {
                heap_docs.swap(parent, idx);
                heap_scores.swap(parent, idx);
                idx = parent;
            } else {
                break;
            }
        }
        return hlen + 1;
    }
    if !hit_worse(heap_scores[0], heap_docs[0], score, doc_id) {
        return hlen;
    }
    heap_docs[0] = doc_id;
    heap_scores[0] = score;
    let mut idx = 0usize;
    loop {
        let left = idx * 2 + 1;
        if left >= 10 {
            break;
        }
        let mut smallest = left;
        let right = left + 1;
        if right < 10
            && hit_worse(heap_scores[right], heap_docs[right], heap_scores[left], heap_docs[left])
        {
            smallest = right;
        }
        if hit_worse(heap_scores[smallest], heap_docs[smallest], heap_scores[idx], heap_docs[idx]) {
            heap_docs.swap(idx, smallest);
            heap_scores.swap(idx, smallest);
            idx = smallest;
        } else {
            break;
        }
    }
    hlen
}

fn fold_top_hits(
    qid: usize,
    heap_docs: &mut [usize; 10],
    heap_scores: &mut [f64; 10],
    hlen: usize,
) -> i64 {
    for i in 1..hlen {
        let kd = heap_docs[i];
        let ks = heap_scores[i];
        let mut j = i;
        while j > 0 && hit_worse(heap_scores[j - 1], heap_docs[j - 1], ks, kd) {
            heap_docs[j] = heap_docs[j - 1];
            heap_scores[j] = heap_scores[j - 1];
            j -= 1;
        }
        heap_docs[j] = kd;
        heap_scores[j] = ks;
    }
    let mut qh = ((qid as i64) + 1) % 1000000007;
    for r in 0..hlen {
        let qscore = (heap_scores[r] * 10000.0 + 0.5) as i64;
        qh = (qh * 31 + (heap_docs[r] as i64) * 17 + qscore) % 1000000007;
    }
    qh
}

fn run_query_range(idx: &SearchIndex, q_start: usize, q_end: usize) -> WorkerResult {
    let p_off = &idx.posting_off;
    let p_docs = &idx.posting_docs;
    let p_tfs = &idx.posting_tfs;
    let t_idf = &idx.term_idf;
    let d_norm = &idx.doc_norm;
    let vocab = &idx.vocab;
    let vocab_id = &idx.vocab_id;
    let k1_plus_1 = 2.2_f64;

    let mut heap_docs = [0usize; 10];
    let mut heap_scores = [0.0_f64; 10];
    let mut checksum: i64 = 0;
    let mut total_hits: i64 = 0;

    for qid in q_start..q_end {
        let mut qs = lcg_next(((qid as i64) * 265443 + 13579) % 2147483648);
        qs = lcg_next(qs);
        let mut hlen = 0usize;

        if qid % 2 == 0 {
            let w0 = ((qs / 256) % 288) as usize;
            qs = lcg_next(qs);
            let mut w1 = 32 + ((qs / 256) % 256) as usize;
            if w1 == w0 {
                w1 = 32 + ((w1 - 31) % 256);
            }
            let three = (qid / 2) % 2 == 0;
            let mut w2 = 0usize;
            if three {
                qs = lcg_next(qs);
                w2 = ((qs / 256) % 288) as usize;
                if w2 == w0 || w2 == w1 {
                    w2 = (w2 + 7) % 288;
                    if w2 == w0 || w2 == w1 {
                        w2 = (w2 + 13) % 288;
                    }
                }
            }

            let term0: &str = if qid % 20 == 18 {
                "zxqmissing"
            } else {
                &vocab[w0]
            };
            if let Some(&t0) = vocab_id.get(term0) {
                if let Some(&t1) = vocab_id.get(vocab[w1].as_str()) {
                    let (mut s0, mut e0, mut idf0) = (p_off[t0], p_off[t0 + 1], t_idf[t0]);
                    let (mut s1, mut e1, mut idf1) = (p_off[t1], p_off[t1 + 1], t_idf[t1]);
                    if !three {
                        if e1 - s1 < e0 - s0 {
                            std::mem::swap(&mut s0, &mut s1);
                            std::mem::swap(&mut e0, &mut e1);
                            std::mem::swap(&mut idf0, &mut idf1);
                        }
                        let (mut i0, mut i1) = (s0, s1);
                        while i0 < e0 && i1 < e1 {
                            let d0 = p_docs[i0];
                            let d1 = p_docs[i1];
                            if d0 == d1 {
                                let dn = d_norm[d0];
                                let tf0 = p_tfs[i0] as f64;
                                let tf1 = p_tfs[i1] as f64;
                                let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn)
                                    + idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                                hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                                i0 += 1;
                                i1 += 1;
                            } else if d0 < d1 {
                                i0 += 1;
                            } else {
                                i1 += 1;
                            }
                        }
                    } else if let Some(&t2) = vocab_id.get(vocab[w2].as_str()) {
                        let (mut s2, mut e2, mut idf2) = (p_off[t2], p_off[t2 + 1], t_idf[t2]);
                        if e1 - s1 < e0 - s0 {
                            std::mem::swap(&mut s0, &mut s1);
                            std::mem::swap(&mut e0, &mut e1);
                            std::mem::swap(&mut idf0, &mut idf1);
                        }
                        if e2 - s2 < e1 - s1 {
                            std::mem::swap(&mut s1, &mut s2);
                            std::mem::swap(&mut e1, &mut e2);
                            std::mem::swap(&mut idf1, &mut idf2);
                        }
                        if e1 - s1 < e0 - s0 {
                            std::mem::swap(&mut s0, &mut s1);
                            std::mem::swap(&mut e0, &mut e1);
                            std::mem::swap(&mut idf0, &mut idf1);
                        }
                        let (mut i0, mut i1, mut i2) = (s0, s1, s2);
                        while i0 < e0 && i1 < e1 && i2 < e2 {
                            let d0 = p_docs[i0];
                            let d1 = p_docs[i1];
                            let d2 = p_docs[i2];
                            if d0 == d1 && d1 == d2 {
                                let dn = d_norm[d0];
                                let tf0 = p_tfs[i0] as f64;
                                let tf1 = p_tfs[i1] as f64;
                                let tf2 = p_tfs[i2] as f64;
                                let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn)
                                    + idf1 * (tf1 * k1_plus_1) / (tf1 + dn)
                                    + idf2 * (tf2 * k1_plus_1) / (tf2 + dn);
                                hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                                i0 += 1;
                                i1 += 1;
                                i2 += 1;
                            } else {
                                let mx = d0.max(d1).max(d2);
                                while i0 < e0 && p_docs[i0] < mx {
                                    i0 += 1;
                                }
                                while i1 < e1 && p_docs[i1] < mx {
                                    i1 += 1;
                                }
                                while i2 < e2 && p_docs[i2] < mx {
                                    i2 += 1;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            let w0 = 32 + ((qs / 256) % 256) as usize;
            qs = lcg_next(qs);
            let w1 = 288 + ((qs / 256) % 1760) as usize;
            let term0: &str = if qid % 20 == 19 {
                "zxqmissing"
            } else {
                &vocab[w0]
            };
            let opt0 = vocab_id.get(term0).copied();
            let opt1 = vocab_id.get(vocab[w1].as_str()).copied();
            match (opt0, opt1) {
                (Some(t0), Some(t1)) => {
                    let (mut i0, e0, idf0) = (p_off[t0], p_off[t0 + 1], t_idf[t0]);
                    let (mut i1, e1, idf1) = (p_off[t1], p_off[t1 + 1], t_idf[t1]);
                    while i0 < e0 && i1 < e1 {
                        let d0 = p_docs[i0];
                        let d1 = p_docs[i1];
                        if d0 == d1 {
                            let dn = d_norm[d0];
                            let tf0 = p_tfs[i0] as f64;
                            let tf1 = p_tfs[i1] as f64;
                            let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn)
                                + idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                            hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                            i0 += 1;
                            i1 += 1;
                        } else if d0 < d1 {
                            let dn = d_norm[d0];
                            let tf0 = p_tfs[i0] as f64;
                            let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                            hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                            i0 += 1;
                        } else {
                            let dn = d_norm[d1];
                            let tf1 = p_tfs[i1] as f64;
                            let sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                            hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d1, sc);
                            i1 += 1;
                        }
                    }
                    while i0 < e0 {
                        let d0 = p_docs[i0];
                        let dn = d_norm[d0];
                        let tf0 = p_tfs[i0] as f64;
                        let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                        hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                        i0 += 1;
                    }
                    while i1 < e1 {
                        let d1 = p_docs[i1];
                        let dn = d_norm[d1];
                        let tf1 = p_tfs[i1] as f64;
                        let sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                        hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d1, sc);
                        i1 += 1;
                    }
                }
                (Some(t0), None) => {
                    let (mut i0, e0, idf0) = (p_off[t0], p_off[t0 + 1], t_idf[t0]);
                    while i0 < e0 {
                        let d0 = p_docs[i0];
                        let dn = d_norm[d0];
                        let tf0 = p_tfs[i0] as f64;
                        let sc = idf0 * (tf0 * k1_plus_1) / (tf0 + dn);
                        hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d0, sc);
                        i0 += 1;
                    }
                }
                (None, Some(t1)) => {
                    let (mut i1, e1, idf1) = (p_off[t1], p_off[t1 + 1], t_idf[t1]);
                    while i1 < e1 {
                        let d1 = p_docs[i1];
                        let dn = d_norm[d1];
                        let tf1 = p_tfs[i1] as f64;
                        let sc = idf1 * (tf1 * k1_plus_1) / (tf1 + dn);
                        hlen = heap_push_top10(&mut heap_docs, &mut heap_scores, hlen, d1, sc);
                        i1 += 1;
                    }
                }
                (None, None) => {}
            }
        }

        let qh = fold_top_hits(qid, &mut heap_docs, &mut heap_scores, hlen);
        checksum = (checksum + qh) % 1000000007;
        total_hits += hlen as i64;
    }

    WorkerResult {
        checksum,
        hits: total_hits,
    }
}

fn main() {
    let mode = arg_text(1, "single");
    let num_docs = arg_int(2, 40000);
    let num_queries = arg_int(3, 12000);
    let workers = arg_int(4, 16);

    let t0 = Instant::now();
    let vocab = build_vocab();
    let vocab_cap = build_vocab_cap(&vocab);
    let docs = generate_docs(num_docs, &vocab, &vocab_cap);
    let t1 = Instant::now();
    let idx = build_index(&docs, vocab);
    let t2 = Instant::now();

    let mut checksum: i64 = 0;
    let mut total_hits: i64 = 0;
    let mut eff_workers = 1usize;
    if mode == "parallel" && workers > 1 {
        eff_workers = workers;
        let idx_ref = &idx;
        let results: Vec<WorkerResult> = thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|w| {
                    let q_start = (w * num_queries) / workers;
                    let q_end = ((w + 1) * num_queries) / workers;
                    s.spawn(move || run_query_range(idx_ref, q_start, q_end))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in results {
            checksum = (checksum + r.checksum) % 1000000007;
            total_hits += r.hits;
        }
    } else {
        let res = run_query_range(&idx, 0, num_queries);
        checksum = res.checksum;
        total_hits = res.hits;
    }

    let t3 = Instant::now();
    println!(
        "search_index mode={} docs={} queries={} workers={} vocab={} postings={} hits={} gen_ms={} index_ms={} query_ms={} total_ms={} checksum={}",
        mode,
        num_docs,
        num_queries,
        eff_workers,
        idx.term_idf.len(),
        idx.total_postings,
        total_hits,
        t1.duration_since(t0).as_millis(),
        t2.duration_since(t1).as_millis(),
        t3.duration_since(t2).as_millis(),
        t3.duration_since(t0).as_millis(),
        checksum
    );
}
