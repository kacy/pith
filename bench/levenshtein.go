// levenshtein: go counterpart of bench/levenshtein.pith.
//
// builds the exact same deterministic byte corpus from a 31-bit LCG and runs
// the same 1-row Wagner-Fischer edit distance kernel with a reused row buffer.
//
// build: go build -o bench/levenshtein_go bench/levenshtein.go
// run:   ./bench/levenshtein_go 80 350 650
package main

import (
	"fmt"
	"os"
	"strconv"
)

func parseArg(index int, fallback int) int {
	if len(os.Args) > index {
		if n, err := strconv.Atoi(os.Args[index]); err == nil && n > 0 {
			return n
		}
	}
	return fallback
}

func lcgNext(state int64) int64 {
	return (state*1103515245 + 12345) & 0x7fffffff
}

func buildCorpus(count, minLen, maxLen int) [][]byte {
	state := int64(42)
	words := make([][]byte, 0, count)
	span := int64(maxLen - minLen + 1)
	for k := 0; k < count; k++ {
		state = lcgNext(state)
		wlen := minLen + int(state%span)
		buf := make([]byte, wlen)
		for i := 0; i < wlen; i++ {
			state = lcgNext(state)
			ch := state % 27
			if ch == 26 {
				buf[i] = 32
			} else {
				buf[i] = byte(97 + ch)
			}
		}
		words = append(words, buf)
	}
	return words
}

func levenshtein(a, b []byte, row []int64) int64 {
	if len(a) < len(b) {
		a, b = b, a
	}
	m := len(a)
	n := len(b)
	for j := 0; j <= n; j++ {
		row[j] = int64(j)
	}
	for i := 1; i <= m; i++ {
		c1 := a[i-1]
		prevDiag := int64(i - 1)
		left := int64(i)
		row[0] = left
		for j := 1; j <= n; j++ {
			up := row[j]
			cost := int64(1)
			if c1 == b[j-1] {
				cost = 0
			}
			sub := prevDiag + cost
			best := min(min(up+1, sub), left+1)
			prevDiag = up
			left = best
			row[j] = best
		}
	}
	return row[n]
}

func main() {
	count := parseArg(1, 80)
	minLen := parseArg(2, 350)
	maxLen := parseArg(3, 650)
	words := buildCorpus(count, minLen, maxLen)
	row := make([]int64, maxLen+1)

	var total int64
	minD := int64(1000000000)
	pairs := 0
	for i := range words {
		for j := range words {
			if i == j {
				continue
			}
			d := levenshtein(words[i], words[j], row)
			if d < minD {
				minD = d
			}
			total += d
			pairs++
		}
	}
	fmt.Printf("checksum=%d pairs=%d min=%d\n", total, pairs, minD)
}
