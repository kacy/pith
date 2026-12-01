// map_churn: go counterpart of bench/map_churn.pith.
//
// large working-set map churn with heap-valued struct entries: inserts n
// distinct scattered keys, looks up and replaces every entry alongside n
// missing lookups, deletes half the map, re-inserts new entries through the
// deleted slots, and iterates all remaining values. exercises growth,
// rehashing, cache misses, tombstones and struct values beyond L1/L2 cache.
//
// build: go build -o bench/map_churn_go bench/map_churn.go
// run:   ./bench/map_churn_go <int_struct|string_struct> <keys> <rounds>
package main

import (
	"fmt"
	"os"
	"strconv"
)

type Record struct {
	id    int64
	score int64
	count int64
	tag   string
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

func makeTags() []string {
	tags := make([]string, 16)
	for i := 0; i < 16; i++ {
		tags[i] = "region-" + strconv.Itoa(i) + "-zone"
	}
	return tags
}

func intKey(i int64) int64 {
	return (i*104729 + 13) % 1000000007
}

func runIntStruct(n, rounds int) int64 {
	tags := makeTags()
	var checksum int64
	for r := 0; r < rounds; r++ {
		m := make(map[int64]Record)
		for i := 0; i < n; i++ {
			k := intKey(int64(i))
			m[k] = Record{
				id:    int64(i),
				score: int64((i*7 + r) % 1000),
				count: 1,
				tag:   tags[i%16],
			}
		}
		var misses int64
		for i := 0; i < n; i++ {
			k := intKey(int64(i))
			if rec, ok := m[k]; ok {
				m[k] = Record{
					id:    rec.id,
					score: rec.score + int64(i%7) + 1,
					count: rec.count + 1,
					tag:   tags[(i+r)%16],
				}
			}
			missK := intKey(int64(n + i))
			if _, ok := m[missK]; !ok {
				misses++
			}
		}
		for i := 0; i < n; i += 2 {
			delete(m, intKey(int64(i)))
		}
		half := n / 2
		for i := 0; i < half; i++ {
			k := intKey(int64(n + i))
			m[k] = Record{
				id:    int64(n + i),
				score: int64((i*11 + r) % 1000),
				count: 3,
				tag:   tags[(i+3)%16],
			}
		}
		var roundSum int64
		for _, rec := range m {
			roundSum += rec.id*3 + rec.score*5 + rec.count*7 + int64(len(rec.tag))
		}
		checksum += roundSum + misses + int64(len(m))
	}
	return checksum
}

func runStringStruct(n, rounds int) int64 {
	tags := makeTags()
	keys := make([]string, 2*n)
	for i := 0; i < 2*n; i++ {
		keys[i] = "svc-" + strconv.Itoa(int(intKey(int64(i)))) + "-item"
	}
	var checksum int64
	for r := 0; r < rounds; r++ {
		m := make(map[string]Record)
		for i := 0; i < n; i++ {
			k := keys[i]
			m[k] = Record{
				id:    int64(i),
				score: int64((i*7 + r) % 1000),
				count: 1,
				tag:   tags[i%16],
			}
		}
		var misses int64
		for i := 0; i < n; i++ {
			k := keys[i]
			if rec, ok := m[k]; ok {
				m[k] = Record{
					id:    rec.id,
					score: rec.score + int64(i%7) + 1,
					count: rec.count + 1,
					tag:   tags[(i+r)%16],
				}
			}
			if _, ok := m[keys[n+i]]; !ok {
				misses++
			}
		}
		for i := 0; i < n; i += 2 {
			delete(m, keys[i])
		}
		half := n / 2
		for i := 0; i < half; i++ {
			k := keys[n+i]
			m[k] = Record{
				id:    int64(n + i),
				score: int64((i*11 + r) % 1000),
				count: 3,
				tag:   tags[(i+3)%16],
			}
		}
		var roundSum int64
		for _, rec := range m {
			roundSum += rec.id*3 + rec.score*5 + rec.count*7 + int64(len(rec.tag))
		}
		checksum += roundSum + misses + int64(len(m))
	}
	return checksum
}

func main() {
	flavor := argText(1, "int_struct")
	n := argInt(2, 100000)
	rounds := argInt(3, 4)
	var checksum int64
	if flavor == "string_struct" {
		checksum = runStringStruct(n, rounds)
	} else {
		checksum = runIntStruct(n, rounds)
	}
	fmt.Printf("map_churn flavor=%s keys=%d rounds=%d\n", flavor, n, rounds)
	fmt.Printf("checksum=%d\n", checksum)
}
