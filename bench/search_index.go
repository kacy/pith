// search_index: go counterpart of bench/search_index.pith.
//
// in-memory inverted index and bm25 top-10 ranked query engine using only the
// go standard library. generates the identical deterministic corpus, builds
// and seals the same columnar segment, and executes identical conjunctive AND
// and disjunctive OR queries (single-threaded or shared read-only across
// goroutines), producing the exact same checksum.
//
// build: go build -o bench/search_index_go bench/search_index.go
// run:   ./bench/search_index_go <single|parallel> <docs> <queries> [workers]
package main

import (
	"fmt"
	"math"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"
)

type SearchIndex struct {
	numDocs       int
	totalPostings int
	vocab         []string
	vocabID       map[string]int
	termIDF       []float64
	docNorm       []float64
	postingOff    []int
	postingDocs   []int
	postingTFs    []int
}

type WorkerResult struct {
	checksum int64
	hits     int64
}

func argText(i int, fallback string) string {
	if len(os.Args) > i {
		return os.Args[i]
	}
	return fallback
}

func argInt(i, fallback int) int {
	if v, err := strconv.Atoi(argText(i, "")); err == nil && v > 0 {
		return v
	}
	return fallback
}

func lcgNext(state int64) int64 {
	return (state*1103515245 + 12345) % 2147483648
}

func buildVocab() []string {
	prefixes := []string{
		"net", "auth", "tls", "cache", "rpc", "sql", "http", "json",
		"raft", "shard", "queue", "trace", "metric", "worker", "pool", "proxy",
		"disk", "page", "heap", "lock", "ring", "pipe", "sync", "blob",
		"cert", "hash", "sort", "tree", "grid", "wire", "mesh", "node",
	}
	suffixes := []string{
		"read", "write", "scan", "seek", "send", "recv", "bind", "dial",
		"open", "drop", "free", "grow", "trim", "pack", "push", "pull",
		"load", "save", "ping", "poll", "wake", "park", "wait", "join",
		"fork", "step", "loop", "skip", "find", "keep", "copy", "move",
		"swap", "sort", "rank", "score", "hash", "sign", "seal", "mask",
		"wrap", "call", "emit", "pass", "fail", "warn", "info", "stat",
		"flag", "mode", "path", "port", "host", "zone", "tier", "slot",
		"head", "tail", "root", "leaf", "edge", "link", "span", "view",
	}
	vocab := make([]string, 0, len(prefixes)*len(suffixes))
	for _, p := range prefixes {
		for _, s := range suffixes {
			vocab = append(vocab, p+s)
		}
	}
	return vocab
}

func buildVocabCap(vocab []string) []string {
	out := make([]string, len(vocab))
	for i, w := range vocab {
		out[i] = string(w[0]-32) + w[1:]
	}
	return out
}

func generateDocs(numDocs int, vocab, vocabCap []string) []string {
	docs := make([]string, numDocs)
	var b strings.Builder
	b.Grow(640)
	var state int64 = 20261210
	for docID := 0; docID < numDocs; docID++ {
		b.Reset()
		state = lcgNext(state)
		wordCount := 36 + int((state/256)%28)
		for w := 0; w < wordCount; w++ {
			if w > 0 {
				switch (w + docID) % 5 {
				case 0:
					b.WriteByte(' ')
				case 1:
					b.WriteString(", ")
				case 2:
					b.WriteString(": ")
				case 3:
					b.WriteByte('/')
				default:
					b.WriteByte('-')
				}
			}
			state = lcgNext(state)
			r := (state / 256) % 100
			state = lcgNext(state)
			v := int(state / 256)
			var tidx int
			if r < 35 {
				tidx = v % 32
			} else if r < 75 {
				tidx = 32 + (v % 256)
			} else {
				tidx = 288 + (v % 1760)
			}
			if (w+docID)%5 == 0 {
				b.WriteString(vocabCap[tidx])
			} else {
				b.WriteString(vocab[tidx])
			}
			if w%11 == 5 {
				b.WriteString(" x")
			}
		}
		docs[docID] = b.String()
	}
	return docs
}

func buildIndex(docs []string, vocab []string) *SearchIndex {
	vocabID := make(map[string]int, 2048)
	var termDocs [][]int
	var termTFs [][]int
	docLen := make([]int, len(docs))
	var totalTokens int64
	var tokBuf []byte

	addToken := func(tok string, docID int) {
		if tid, ok := vocabID[tok]; ok {
			dlist := termDocs[tid]
			tlist := termTFs[tid]
			last := len(dlist) - 1
			if last >= 0 && dlist[last] == docID {
				tlist[last]++
			} else {
				termDocs[tid] = append(dlist, docID)
				termTFs[tid] = append(tlist, 1)
			}
		} else {
			tid := len(termDocs)
			vocabID[tok] = tid
			termDocs = append(termDocs, []int{docID})
			termTFs = append(termTFs, []int{1})
		}
	}

	addTokenLower := func(raw []byte, docID int) {
		if tid, ok := vocabID[string(raw)]; ok {
			dlist := termDocs[tid]
			tlist := termTFs[tid]
			last := len(dlist) - 1
			if last >= 0 && dlist[last] == docID {
				tlist[last]++
			} else {
				termDocs[tid] = append(dlist, docID)
				termTFs[tid] = append(tlist, 1)
			}
		} else {
			tid := len(termDocs)
			vocabID[string(raw)] = tid
			termDocs = append(termDocs, []int{docID})
			termTFs = append(termTFs, []int{1})
		}
	}

	for docID, doc := range docs {
		n := len(doc)
		dlen := 0
		tokStart := 0
		inTok := false
		hasUpper := false
		for i := 0; i < n; i++ {
			b := doc[i]
			isLower := b >= 'a' && b <= 'z'
			isUpper := b >= 'A' && b <= 'Z'
			isDigit := b >= '0' && b <= '9'
			if isLower || isUpper || isDigit {
				if !inTok {
					tokStart = i
					inTok = true
					hasUpper = isUpper
				} else if isUpper {
					hasUpper = true
				}
			} else if inTok {
				if i-tokStart >= 2 {
					dlen++
					if !hasUpper {
						addToken(doc[tokStart:i], docID)
					} else {
						tokBuf = tokBuf[:0]
						for k := tokStart; k < i; k++ {
							c := doc[k]
							if c >= 'A' && c <= 'Z' {
								c += 32
							}
							tokBuf = append(tokBuf, c)
						}
						addTokenLower(tokBuf, docID)
					}
				}
				inTok = false
				hasUpper = false
			}
		}
		if inTok && n-tokStart >= 2 {
			dlen++
			if !hasUpper {
				addToken(doc[tokStart:n], docID)
			} else {
				tokBuf = tokBuf[:0]
				for k := tokStart; k < n; k++ {
					c := doc[k]
					if c >= 'A' && c <= 'Z' {
						c += 32
					}
					tokBuf = append(tokBuf, c)
				}
				addTokenLower(tokBuf, docID)
			}
		}
		docLen[docID] = dlen
		totalTokens += int64(dlen)
	}

	numDocs := len(docs)
	const k1 = 1.2
	const bParam = 0.75
	avgDL := float64(totalTokens) / float64(numDocs)
	docNorm := make([]float64, numDocs)
	for d := 0; d < numDocs; d++ {
		docNorm[d] = k1 * (1.0 - bParam + bParam*(float64(docLen[d])/avgDL))
	}

	numTerms := len(termDocs)
	totalPostings := 0
	for tid := 0; tid < numTerms; tid++ {
		totalPostings += len(termDocs[tid])
	}
	termIDF := make([]float64, numTerms)
	postingOff := make([]int, numTerms+1)
	postingDocs := make([]int, 0, totalPostings)
	postingTFs := make([]int, 0, totalPostings)
	for tid := 0; tid < numTerms; tid++ {
		df := len(termDocs[tid])
		rawIDF := math.Log((float64(numDocs-df)+0.5)/(float64(df)+0.5) + 1.0)
		termIDF[tid] = float64(int64(rawIDF*1000000.0+0.5)) / 1000000.0
		postingDocs = append(postingDocs, termDocs[tid]...)
		postingTFs = append(postingTFs, termTFs[tid]...)
		postingOff[tid+1] = len(postingDocs)
	}

	return &SearchIndex{
		numDocs:       numDocs,
		totalPostings: totalPostings,
		vocab:         vocab,
		vocabID:       vocabID,
		termIDF:       termIDF,
		docNorm:       docNorm,
		postingOff:    postingOff,
		postingDocs:   postingDocs,
		postingTFs:    postingTFs,
	}
}

func hitWorse(scoreA float64, docA int, scoreB float64, docB int) bool {
	if scoreA < scoreB {
		return true
	}
	if scoreA > scoreB {
		return false
	}
	return docA > docB
}

func heapPushTop10(heapDocs *[10]int, heapScores *[10]float64, hlen, docID int, score float64) int {
	if hlen < 10 {
		heapDocs[hlen] = docID
		heapScores[hlen] = score
		idx := hlen
		for idx > 0 {
			parent := (idx - 1) / 2
			if hitWorse(heapScores[idx], heapDocs[idx], heapScores[parent], heapDocs[parent]) {
				heapDocs[parent], heapDocs[idx] = heapDocs[idx], heapDocs[parent]
				heapScores[parent], heapScores[idx] = heapScores[idx], heapScores[parent]
				idx = parent
			} else {
				break
			}
		}
		return hlen + 1
	}
	if !hitWorse(heapScores[0], heapDocs[0], score, docID) {
		return hlen
	}
	heapDocs[0] = docID
	heapScores[0] = score
	idx := 0
	for {
		left := idx*2 + 1
		if left >= 10 {
			break
		}
		smallest := left
		right := left + 1
		if right < 10 && hitWorse(heapScores[right], heapDocs[right], heapScores[left], heapDocs[left]) {
			smallest = right
		}
		if hitWorse(heapScores[smallest], heapDocs[smallest], heapScores[idx], heapDocs[idx]) {
			heapDocs[idx], heapDocs[smallest] = heapDocs[smallest], heapDocs[idx]
			heapScores[idx], heapScores[smallest] = heapScores[smallest], heapScores[idx]
			idx = smallest
		} else {
			break
		}
	}
	return hlen
}

func foldTopHits(qid int, heapDocs *[10]int, heapScores *[10]float64, hlen int) int64 {
	for i := 1; i < hlen; i++ {
		kd := heapDocs[i]
		ks := heapScores[i]
		j := i - 1
		for j >= 0 && hitWorse(heapScores[j], heapDocs[j], ks, kd) {
			heapDocs[j+1] = heapDocs[j]
			heapScores[j+1] = heapScores[j]
			j--
		}
		heapDocs[j+1] = kd
		heapScores[j+1] = ks
	}
	qh := int64(qid+1) % 1000000007
	for r := 0; r < hlen; r++ {
		qscore := int64(heapScores[r]*10000.0 + 0.5)
		qh = (qh*31 + int64(heapDocs[r])*17 + qscore) % 1000000007
	}
	return qh
}

func runQueryRange(idx *SearchIndex, qStart, qEnd int) WorkerResult {
	pOff := idx.postingOff
	pDocs := idx.postingDocs
	pTFs := idx.postingTFs
	tIDF := idx.termIDF
	dNorm := idx.docNorm
	vocab := idx.vocab
	vocabID := idx.vocabID
	const k1Plus1 = 2.2

	var heapDocs [10]int
	var heapScores [10]float64
	var checksum int64
	var totalHits int64

	for qid := qStart; qid < qEnd; qid++ {
		qs := lcgNext((int64(qid)*265443 + 13579) % 2147483648)
		qs = lcgNext(qs)
		hlen := 0

		if qid%2 == 0 {
			w0 := int((qs / 256) % 288)
			qs = lcgNext(qs)
			w1 := 32 + int((qs/256)%256)
			if w1 == w0 {
				w1 = 32 + ((w1 - 31) % 256)
			}
			three := (qid/2)%2 == 0
			w2 := 0
			if three {
				qs = lcgNext(qs)
				w2 = int((qs / 256) % 288)
				if w2 == w0 || w2 == w1 {
					w2 = (w2 + 7) % 288
					if w2 == w0 || w2 == w1 {
						w2 = (w2 + 13) % 288
					}
				}
			}

			term0 := vocab[w0]
			if qid%20 == 18 {
				term0 = "zxqmissing"
			}
			if t0, ok0 := vocabID[term0]; ok0 {
				if t1, ok1 := vocabID[vocab[w1]]; ok1 {
					s0, e0, idf0 := pOff[t0], pOff[t0+1], tIDF[t0]
					s1, e1, idf1 := pOff[t1], pOff[t1+1], tIDF[t1]
					if !three {
						if e1-s1 < e0-s0 {
							s0, e0, idf0, s1, e1, idf1 = s1, e1, idf1, s0, e0, idf0
						}
						i0, i1 := s0, s1
						for i0 < e0 && i1 < e1 {
							d0 := pDocs[i0]
							d1 := pDocs[i1]
							if d0 == d1 {
								dn := dNorm[d0]
								tf0 := float64(pTFs[i0])
								tf1 := float64(pTFs[i1])
								sc := idf0*(tf0*k1Plus1)/(tf0+dn) + idf1*(tf1*k1Plus1)/(tf1+dn)
								hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
								i0++
								i1++
							} else if d0 < d1 {
								i0++
							} else {
								i1++
							}
						}
					} else if t2, ok2 := vocabID[vocab[w2]]; ok2 {
						s2, e2, idf2 := pOff[t2], pOff[t2+1], tIDF[t2]
						if e1-s1 < e0-s0 {
							s0, e0, idf0, s1, e1, idf1 = s1, e1, idf1, s0, e0, idf0
						}
						if e2-s2 < e1-s1 {
							s1, e1, idf1, s2, e2, idf2 = s2, e2, idf2, s1, e1, idf1
						}
						if e1-s1 < e0-s0 {
							s0, e0, idf0, s1, e1, idf1 = s1, e1, idf1, s0, e0, idf0
						}
						i0, i1, i2 := s0, s1, s2
						for i0 < e0 && i1 < e1 && i2 < e2 {
							d0 := pDocs[i0]
							d1 := pDocs[i1]
							d2 := pDocs[i2]
							if d0 == d1 && d1 == d2 {
								dn := dNorm[d0]
								tf0 := float64(pTFs[i0])
								tf1 := float64(pTFs[i1])
								tf2 := float64(pTFs[i2])
								sc := idf0*(tf0*k1Plus1)/(tf0+dn) + idf1*(tf1*k1Plus1)/(tf1+dn) + idf2*(tf2*k1Plus1)/(tf2+dn)
								hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
								i0++
								i1++
								i2++
							} else {
								mx := d0
								if d1 > mx {
									mx = d1
								}
								if d2 > mx {
									mx = d2
								}
								for i0 < e0 && pDocs[i0] < mx {
									i0++
								}
								for i1 < e1 && pDocs[i1] < mx {
									i1++
								}
								for i2 < e2 && pDocs[i2] < mx {
									i2++
								}
							}
						}
					}
				}
			}
		} else {
			w0 := 32 + int((qs/256)%256)
			qs = lcgNext(qs)
			w1 := 288 + int((qs/256)%1760)
			term0 := vocab[w0]
			if qid%20 == 19 {
				term0 = "zxqmissing"
			}
			t0, ok0 := vocabID[term0]
			t1, ok1 := vocabID[vocab[w1]]
			if ok0 && ok1 {
				i0, e0, idf0 := pOff[t0], pOff[t0+1], tIDF[t0]
				i1, e1, idf1 := pOff[t1], pOff[t1+1], tIDF[t1]
				for i0 < e0 && i1 < e1 {
					d0 := pDocs[i0]
					d1 := pDocs[i1]
					if d0 == d1 {
						dn := dNorm[d0]
						tf0 := float64(pTFs[i0])
						tf1 := float64(pTFs[i1])
						sc := idf0*(tf0*k1Plus1)/(tf0+dn) + idf1*(tf1*k1Plus1)/(tf1+dn)
						hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
						i0++
						i1++
					} else if d0 < d1 {
						dn := dNorm[d0]
						tf0 := float64(pTFs[i0])
						sc := idf0 * (tf0 * k1Plus1) / (tf0 + dn)
						hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
						i0++
					} else {
						dn := dNorm[d1]
						tf1 := float64(pTFs[i1])
						sc := idf1 * (tf1 * k1Plus1) / (tf1 + dn)
						hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d1, sc)
						i1++
					}
				}
				for i0 < e0 {
					d0 := pDocs[i0]
					dn := dNorm[d0]
					tf0 := float64(pTFs[i0])
					sc := idf0 * (tf0 * k1Plus1) / (tf0 + dn)
					hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
					i0++
				}
				for i1 < e1 {
					d1 := pDocs[i1]
					dn := dNorm[d1]
					tf1 := float64(pTFs[i1])
					sc := idf1 * (tf1 * k1Plus1) / (tf1 + dn)
					hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d1, sc)
					i1++
				}
			} else if ok0 {
				i0, e0, idf0 := pOff[t0], pOff[t0+1], tIDF[t0]
				for i0 < e0 {
					d0 := pDocs[i0]
					dn := dNorm[d0]
					tf0 := float64(pTFs[i0])
					sc := idf0 * (tf0 * k1Plus1) / (tf0 + dn)
					hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d0, sc)
					i0++
				}
			} else if ok1 {
				i1, e1, idf1 := pOff[t1], pOff[t1+1], tIDF[t1]
				for i1 < e1 {
					d1 := pDocs[i1]
					dn := dNorm[d1]
					tf1 := float64(pTFs[i1])
					sc := idf1 * (tf1 * k1Plus1) / (tf1 + dn)
					hlen = heapPushTop10(&heapDocs, &heapScores, hlen, d1, sc)
					i1++
				}
			}
		}

		qh := foldTopHits(qid, &heapDocs, &heapScores, hlen)
		checksum = (checksum + qh) % 1000000007
		totalHits += int64(hlen)
	}

	return WorkerResult{checksum: checksum, hits: totalHits}
}

func main() {
	mode := argText(1, "single")
	numDocs := argInt(2, 40000)
	numQueries := argInt(3, 12000)
	workers := argInt(4, 16)

	t0 := time.Now()
	vocab := buildVocab()
	vocabCap := buildVocabCap(vocab)
	docs := generateDocs(numDocs, vocab, vocabCap)
	t1 := time.Now()
	idx := buildIndex(docs, vocab)
	t2 := time.Now()

	var checksum int64
	var totalHits int64
	effWorkers := 1
	if mode == "parallel" && workers > 1 {
		effWorkers = workers
		results := make([]WorkerResult, workers)
		var wg sync.WaitGroup
		wg.Add(workers)
		for w := 0; w < workers; w++ {
			w := w
			qStart := (w * numQueries) / workers
			qEnd := ((w + 1) * numQueries) / workers
			go func() {
				defer wg.Done()
				results[w] = runQueryRange(idx, qStart, qEnd)
			}()
		}
		wg.Wait()
		for _, r := range results {
			checksum = (checksum + r.checksum) % 1000000007
			totalHits += r.hits
		}
	} else {
		res := runQueryRange(idx, 0, numQueries)
		checksum = res.checksum
		totalHits = res.hits
	}

	t3 := time.Now()
	fmt.Printf(
		"search_index mode=%s docs=%d queries=%d workers=%d vocab=%d postings=%d hits=%d gen_ms=%d index_ms=%d query_ms=%d total_ms=%d checksum=%d\n",
		mode, numDocs, numQueries, effWorkers, len(idx.termIDF), idx.totalPostings, totalHits,
		t1.Sub(t0).Milliseconds(), t2.Sub(t1).Milliseconds(), t3.Sub(t2).Milliseconds(), t3.Sub(t0).Milliseconds(),
		checksum,
	)
}
