// regex_match: go counterpart of bench/regex_match.pith.
//
// uses go's standard regexp package (RE2 linear-time engine) on the same log
// parsing, email scanning, linear-time backtracking-trap and replace_all
// workloads.
//
// build: go build -o bench/regex_match_go bench/regex_match.go
// run:   ./bench/regex_match_go <logs|search> <rounds>
package main

import (
	"fmt"
	"os"
	"regexp"
	"strconv"
	"strings"
)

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

func hex8(v int) string {
	const digits = "0123456789abcdef"
	var buf [8]byte
	x := v
	for i := 7; i >= 0; i-- {
		buf[i] = digits[x%16]
		x /= 16
	}
	return string(buf[:])
}

func makeLogLines() []string {
	levels := []string{"INFO", "INFO", "WARN", "INFO", "ERROR", "INFO", "DEBUG", "CRITICAL"}
	methods := []string{"GET", "POST", "PUT", "DELETE"}
	paths := []string{"/api/v1/items/42", "/api/v1/orders/99", "/health", "/auth/token"}
	codes := []int{200, 201, 404, 502, 200}
	lines := make([]string, 256)
	for i := 0; i < 256; i++ {
		mm := 10 + (i % 50)
		ss := 10 + ((i * 7) % 50)
		id := hex8(1000000 + i*7919)
		lines[i] = "2026-12-01T12:" + strconv.Itoa(mm) + ":" + strconv.Itoa(ss) + "Z " +
			levels[i%8] + " req-" + id + " " + methods[i%4] + " " + paths[i%4] +
			" status=" + strconv.Itoa(codes[i%5]) + " ms=" + strconv.Itoa((i*13+5)%450) +
			" user=u" + strconv.Itoa(1000+i)
	}
	return lines
}

func runLogs(rounds int) int64 {
	lines := makeLogLines()
	reLevel := regexp.MustCompile(`ERROR|WARN|CRITICAL`)
	reReq := regexp.MustCompile(`([A-Z]+) (/[^ ]+) status=([0-9]+) ms=([0-9]+)`)
	reID := regexp.MustCompile(`req-[0-9a-f]{8}`)

	var matchedLevels, capSum, idSum int64
	for r := 0; r < rounds; r++ {
		for _, line := range lines {
			if reLevel.MatchString(line) {
				matchedLevels++
			}
			if caps := reReq.FindStringSubmatch(line); caps != nil {
				capSum += int64(len(caps[1]) + len(caps[2]) + len(caps[3]) + len(caps[4]))
			}
			ids := reID.FindAllStringIndex(line, -1)
			for _, m := range ids {
				idSum += int64(m[0] + m[1])
			}
		}
	}
	return (matchedLevels*7 + capSum*3 + idSum) % 1000000007
}

func makeCorpus() string {
	users := []string{"alice.smith", "bob_jones", "carol-9", "dave.k"}
	domains := []string{"service-1.example.com", "eu.corp.org", "mail.dev.io", "ops.test.net"}
	parts := make([]string, 128)
	for i := 0; i < 128; i++ {
		line := "entry " + strconv.Itoa(i) + " contact=" + users[i%4] + strconv.Itoa(i%10) + "@" + domains[i%4] +
			" token=" + strconv.Itoa(100000+i*37) + " note=regular service status ok"
		if i%3 == 0 {
			line += " cc=" + users[(i+1)%4] + "@" + domains[(i+2)%4]
		}
		parts[i] = line
	}
	return strings.Join(parts, "\n")
}

func makeRedactText() string {
	parts := make([]string, 64)
	for i := 0; i < 64; i++ {
		parts[i] = "row=" + strconv.Itoa(i) + " token=" + strconv.Itoa(50000+i*19) + " status=ok"
	}
	return strings.Join(parts, " ")
}

func runSearch(rounds int) int64 {
	corpus := makeCorpus()
	redactText := makeRedactText()
	reEmail := regexp.MustCompile(`[a-z0-9._-]+@[a-z0-9.-]+\.[a-z]{2,4}`)
	reTrap := regexp.MustCompile(`a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?a?aaaaaaaaaaaaaaaaaaaa`)
	reTok := regexp.MustCompile(`token=[0-9]+`)
	const trapYes = "aaaaaaaaaaaaaaaaaaaa"
	const trapNo = "aaaaaaaaaaaaaaaaaaab"

	var emailCount, emailSpan, trapHits, redactLen int64
	for r := 0; r < rounds; r++ {
		emails := reEmail.FindAllStringIndex(corpus, -1)
		emailCount += int64(len(emails))
		for _, m := range emails {
			emailSpan = (emailSpan + int64(m[0]+m[1])) % 1000000007
		}
		for t := 0; t < 20; t++ {
			if reTrap.MatchString(trapYes) {
				trapHits++
			}
			if reTrap.MatchString(trapNo) {
				trapHits += 100
			}
		}
		replaced := reTok.ReplaceAllLiteralString(redactText, "token=REDACTED")
		redactLen += int64(len(replaced))
	}
	return (emailCount*13 + emailSpan + trapHits*17 + redactLen) % 1000000007
}

func main() {
	mode := argText(1, "logs")
	rounds := argInt(2, 20)
	var checksum int64
	if mode == "search" {
		checksum = runSearch(rounds)
	} else {
		checksum = runLogs(rounds)
	}
	fmt.Printf("regex_match mode=%s rounds=%d\n", mode, rounds)
	fmt.Printf("checksum=%d\n", checksum)
}
