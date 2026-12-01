// gzip_codec: go counterpart of bench/gzip_codec.pith.
//
// uses go's standard compress/gzip at DefaultCompression on the same ~64 KB
// structured JSON log corpus.
//
// build: go build -o bench/gzip_codec_go bench/gzip_codec.go
// run:   ./bench/gzip_codec_go <encode|decode> <rounds>
package main

import (
	"bytes"
	"compress/gzip"
	"fmt"
	"io"
	"os"
	"strconv"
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

func synthLogs(count int) []byte {
	levels := []string{"INFO", "WARN", "ERROR", "DEBUG"}
	paths := []string{"/api/v1/users", "/api/v1/orders", "/health", "/metrics"}
	var buf bytes.Buffer
	buf.Grow(count * 144)
	for i := 0; i < count; i++ {
		trace := strconv.FormatInt((int64(i)*2654435761+1013904223)%2147483647, 10)
		fmt.Fprintf(&buf, "{\"ts\":\"2026-12-01T18:%d:%dZ\",\"level\":\"%s\",\"svc\":\"checkout\",\"trace\":\"%s\",\"path\":\"%s\",\"status\":%d,\"ms\":%d}\n",
			10+(i%50), 10+((i*7)%50), levels[i%4], trace, paths[i%4], 200+(i%5)*76, i%250)
	}
	return buf.Bytes()
}

func hashBytes(data []byte) int64 {
	var h int64 = 1469598103
	for _, b := range data {
		h = (h*131 + int64(b)) % 1000000007
	}
	return h
}

func gzipCompress(data []byte) []byte {
	var buf bytes.Buffer
	w := gzip.NewWriter(&buf)
	if _, err := w.Write(data); err != nil {
		panic(err)
	}
	if err := w.Close(); err != nil {
		panic(err)
	}
	return buf.Bytes()
}

func gzipDecompress(frame []byte) []byte {
	r, err := gzip.NewReader(bytes.NewReader(frame))
	if err != nil {
		panic(err)
	}
	out, err := io.ReadAll(r)
	if err != nil {
		panic(err)
	}
	if err := r.Close(); err != nil {
		panic(err)
	}
	return out
}

func main() {
	mode := argText(1, "encode")
	rounds := argInt(2, 40)
	raw := synthLogs(480)
	rawLen := len(raw)
	rawHash := hashBytes(raw)

	if mode == "decode" {
		frame := gzipCompress(raw)
		var totalOut int64
		var firstHash int64
		for r := 0; r < rounds; r++ {
			out := gzipDecompress(frame)
			totalOut += int64(len(out))
			if r == 0 {
				firstHash = hashBytes(out)
			}
		}
		fmt.Printf("gzip_codec mode=%s rounds=%d raw=%d comp=%d\n", mode, rounds, rawLen, len(frame))
		fmt.Printf("checksum=%d:%d\n", firstHash, totalOut)
		return
	}

	var lastComp int
	var rtHash int64
	for r := 0; r < rounds; r++ {
		frame := gzipCompress(raw)
		lastComp = len(frame)
		if r == 0 {
			rt := gzipDecompress(frame)
			rtHash = hashBytes(rt)
		}
	}
	if rtHash != rawHash {
		panic("gzip round-trip mismatch")
	}
	fmt.Printf("gzip_codec mode=%s rounds=%d raw=%d comp=%d\n", mode, rounds, rawLen, lastComp)
	fmt.Printf("checksum=%d:%d:%d\n", rtHash, rawLen, rounds)
}
