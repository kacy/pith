// tls_bench: go counterpart of bench/tls_bench.pith.
//
// full TLS 1.3 loopback handshakes (session tickets disabled, ECDSA P-256
// fixture verified against its CA) and encrypted bulk stream transfer using
// go's standard crypto/tls.
//
// build: go build -o bench/tls_bench_go bench/tls_bench.go
// run:   ./bench/tls_bench_go <handshake|bulk> <count_or_mb>
package main

import (
	"crypto/tls"
	"crypto/x509"
	"fmt"
	"io"
	"os"
	"strconv"
)

const (
	certPath = "tests/live/fixtures/localhost-ecdsa.crt"
	keyPath  = "tests/live/fixtures/localhost-ecdsa.key"
	caPath   = "tests/live/fixtures/localhost-ecdsa-ca.crt"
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

func loadConfigs() (*tls.Config, *tls.Config) {
	cert, err := tls.LoadX509KeyPair(certPath, keyPath)
	if err != nil {
		panic(err)
	}
	caPEM, err := os.ReadFile(caPath)
	if err != nil {
		panic(err)
	}
	pool := x509.NewCertPool()
	if !pool.AppendCertsFromPEM(caPEM) {
		panic("bad ca pem")
	}
	serverCfg := &tls.Config{
		Certificates:           []tls.Certificate{cert},
		MinVersion:             tls.VersionTLS13,
		MaxVersion:             tls.VersionTLS13,
		SessionTicketsDisabled: true,
	}
	clientCfg := &tls.Config{
		RootCAs:    pool,
		ServerName: "localhost",
		MinVersion: tls.VersionTLS13,
		MaxVersion: tls.VersionTLS13,
	}
	return serverCfg, clientCfg
}

func readExactSum(r io.Reader, expected int) int64 {
	var buf [16384]byte
	remaining := expected
	firstByte := -1
	lastByte := 0
	for remaining > 0 {
		want := remaining
		if want > len(buf) {
			want = len(buf)
		}
		n, err := r.Read(buf[:want])
		if n > 0 {
			if firstByte < 0 {
				firstByte = int(buf[0])
			}
			lastByte = int(buf[n-1])
			remaining -= n
		}
		if err != nil {
			if remaining == 0 && err == io.EOF {
				break
			}
			panic(err)
		}
	}
	return int64(expected) + int64(firstByte)*7 + int64(lastByte)*13
}

func runHandshake(count int) int64 {
	serverCfg, clientCfg := loadConfigs()
	ln, err := tls.Listen("tcp", "127.0.0.1:0", serverCfg)
	if err != nil {
		panic(err)
	}
	addr := ln.Addr().String()
	done := make(chan struct{})
	go func() {
		defer close(done)
		pong := []byte("pith-tls-pong-01")
		for i := 0; i < count; i++ {
			conn, err := ln.Accept()
			if err != nil {
				panic(err)
			}
			readExactSum(conn, 16)
			if _, err := conn.Write(pong); err != nil {
				panic(err)
			}
			conn.Close()
		}
		ln.Close()
	}()

	ping := []byte("pith-tls-ping-01")
	var checksum int64
	for i := 0; i < count; i++ {
		conn, err := tls.Dial("tcp", addr, clientCfg)
		if err != nil {
			panic(err)
		}
		if _, err := conn.Write(ping); err != nil {
			panic(err)
		}
		checksum += readExactSum(conn, 16)
		conn.Close()
	}
	<-done
	return checksum
}

func makeChunks() [][]byte {
	chunks := make([][]byte, 16)
	for c := 0; c < 16; c++ {
		buf := make([]byte, 16384)
		for j := 0; j < 16384; j++ {
			buf[j] = byte((c*31 + j*13 + 7) % 251)
		}
		chunks[c] = buf
	}
	return chunks
}

func runBulk(mb int) int64 {
	totalChunks := mb * 64
	totalBytes := totalChunks * 16384
	chunks := makeChunks()
	serverCfg, clientCfg := loadConfigs()
	ln, err := tls.Listen("tcp", "127.0.0.1:0", serverCfg)
	if err != nil {
		panic(err)
	}
	addr := ln.Addr().String()
	srvSum := make(chan int64, 1)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			panic(err)
		}
		sum := readExactSum(conn, totalBytes)
		ack := []byte("ok:" + strconv.FormatInt(sum, 10))
		if _, err := conn.Write(ack); err != nil {
			panic(err)
		}
		conn.Close()
		ln.Close()
		srvSum <- sum
	}()

	conn, err := tls.Dial("tcp", addr, clientCfg)
	if err != nil {
		panic(err)
	}
	for i := 0; i < totalChunks; i++ {
		if _, err := conn.Write(chunks[i%16]); err != nil {
			panic(err)
		}
	}
	var ack [64]byte
	n, err := conn.Read(ack[:])
	if n < 3 && err != nil {
		panic(err)
	}
	conn.Close()
	return <-srvSum
}

func main() {
	mode := argText(1, "handshake")
	n := argInt(2, 16)
	var checksum int64
	if mode == "bulk" {
		checksum = runBulk(n)
	} else {
		checksum = runHandshake(n)
	}
	fmt.Printf("tls_bench mode=%s n=%d\n", mode, n)
	fmt.Printf("checksum=%d\n", checksum)
}
