// json_encode: go counterpart of bench/json_encode.pith.
//
// encodes a batch of 32 OrderEvent structs into a JSON array using
// encoding/json.Marshal:
//
//   writer  typed []OrderEvent slice marshaled directly
//   dom     dynamic []map[string]any built fresh each round and marshaled
//   value   a struct that holds the slice, marshaled directly
//
// build: go build -o bench/json_encode_go bench/json_encode.go
// run:   ./bench/json_encode_go <writer|dom|value> <rounds>
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"strconv"
)

type OrderEvent struct {
	Active    bool    `json:"active"`
	Buckets   []int64 `json:"buckets"`
	ID        int64   `json:"id"`
	LatencyUs int64   `json:"latency_us"`
	Message   string  `json:"message"`
	Region    string  `json:"region"`
	Service   string  `json:"service"`
}

type OrderBatch struct {
	Events []OrderEvent `json:"events"`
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

func makeBatch() []OrderEvent {
	services := []string{"gateway", "ledger", "billing", "catalog"}
	regions := []string{"us-east-1", "us-west-2", "eu-central-1", "ap-northeast-1"}
	messages := []string{
		"request completed cleanly",
		"retried upstream \"node-2\" after timeout",
		"path C:\\logs\\api\nline 2",
		"cache hit ratio nominal for shard 7",
	}
	batch := make([]OrderEvent, 32)
	for i := 0; i < 32; i++ {
		batch[i] = OrderEvent{
			Active:    i%3 != 0,
			Buckets:   []int64{int64(10 + i), int64(25 + i*2), int64(100 + i*5), int64(500 + i*11)},
			ID:        int64(10000 + i),
			LatencyUs: int64(120 + (i*37)%900),
			Message:   messages[i%4],
			Region:    regions[i%4],
			Service:   services[i%4],
		}
	}
	return batch
}

func hashBytes(data []byte) int64 {
	var h int64 = 1469598103
	for _, b := range data {
		h = (h*131 + int64(b)) % 1000000007
	}
	return h
}

func encodeDomRound(batch []OrderEvent) ([]byte, error) {
	arr := make([]map[string]any, len(batch))
	for i, ev := range batch {
		b := make([]int64, len(ev.Buckets))
		copy(b, ev.Buckets)
		arr[i] = map[string]any{
			"active":     ev.Active,
			"buckets":    b,
			"id":         ev.ID,
			"latency_us": ev.LatencyUs,
			"message":    ev.Message,
			"region":     ev.Region,
			"service":    ev.Service,
		}
	}
	return json.Marshal(arr)
}

func main() {
	mode := argText(1, "writer")
	rounds := argInt(2, 20000)
	batch := makeBatch()
	orders := OrderBatch{Events: batch}
	var totalBytes int64
	var firstHash int64
	var sampleSum int64
	for r := 0; r < rounds; r++ {
		var raw []byte
		var err error
		if mode == "dom" {
			raw, err = encodeDomRound(batch)
		} else if mode == "value" {
			raw, err = json.Marshal(orders)
		} else {
			raw, err = json.Marshal(batch)
		}
		if err != nil {
			panic(err)
		}
		n := len(raw)
		totalBytes += int64(n)
		if r == 0 {
			firstHash = hashBytes(raw)
		}
		sampleSum += int64(raw[0]) + int64(raw[n/2]) + int64(raw[n-1])
	}
	fmt.Printf("json_encode mode=%s rounds=%d bytes=%d\n", mode, rounds, totalBytes)
	fmt.Printf("checksum=%d:%d:%d\n", firstHash, totalBytes, sampleSum)
}
