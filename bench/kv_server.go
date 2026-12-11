// Go counterpart to bench/kv_server.pith: pipelined RESP2 sharded in-memory KV
// cache with identical 64-shard FNV-1a routing and O(1) index-slab LRU eviction.
//
// Usage:
//
//	go build -o kv_server_go bench/kv_server.go && ./kv_server_go [port] [max_keys]
package main

import (
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"strconv"
	"sync"
)

const (
	numShards      = 64
	defaultPort    = 18379
	defaultMaxKeys = 65536
	readChunk      = 16384
	maxBulkLen     = 1048576
)

func shardIndex(key []byte) int {
	var h uint32 = 2166136261
	for _, b := range key {
		h ^= uint32(b)
		h *= 16777619
	}
	return int(h & (numShards - 1))
}

func parseI64Strict(s string) (int64, bool) {
	n := len(s)
	if n == 0 {
		return 0, false
	}
	i := 0
	neg := false
	if s[0] == '-' {
		neg = true
		i = 1
		if n == 1 {
			return 0, false
		}
	}
	var acc int64
	for ; i < n; i++ {
		c := s[i]
		if c < '0' || c > '9' {
			return 0, false
		}
		d := int64(c - '0')
		if acc < -922337203685477580 {
			return 0, false
		}
		if acc == -922337203685477580 {
			if neg {
				if d > 8 {
					return 0, false
				}
			} else if d > 7 {
				return 0, false
			}
		}
		acc = acc*10 - d
	}
	if neg {
		return acc, true
	}
	return -acc, true
}

type shard struct {
	mu    sync.Mutex
	cap   int
	index map[string]int
	keys  []string
	vals  []string
	prev  []int
	next  []int
	free  []int
	head  int
	tail  int
	size  int
}

func (s *shard) init(capacity int) {
	s.cap = capacity
	s.index = make(map[string]int)
	s.head = -1
	s.tail = -1
}

func (s *shard) unlink(slot int) {
	p := s.prev[slot]
	nx := s.next[slot]
	if p >= 0 {
		s.next[p] = nx
	} else {
		s.head = nx
	}
	if nx >= 0 {
		s.prev[nx] = p
	} else {
		s.tail = p
	}
	s.prev[slot] = -1
	s.next[slot] = -1
}

func (s *shard) linkFront(slot int) {
	s.prev[slot] = -1
	s.next[slot] = s.head
	if s.head >= 0 {
		s.prev[s.head] = slot
	} else {
		s.tail = slot
	}
	s.head = slot
}

func (s *shard) moveToFront(slot int) {
	if s.head == slot {
		return
	}
	s.unlink(slot)
	s.linkFront(slot)
}

func (s *shard) insertNewLocked(key, val string) {
	if s.cap <= 0 {
		return
	}
	if s.size >= s.cap && s.tail >= 0 {
		victim := s.tail
		delete(s.index, s.keys[victim])
		s.unlink(victim)
		s.keys[victim] = key
		s.vals[victim] = val
		s.index[key] = victim
		s.linkFront(victim)
		return
	}
	var slot int
	if n := len(s.free); n > 0 {
		slot = s.free[n-1]
		s.free = s.free[:n-1]
		s.keys[slot] = key
		s.vals[slot] = val
		s.prev[slot] = -1
		s.next[slot] = -1
	} else {
		slot = len(s.keys)
		s.keys = append(s.keys, key)
		s.vals = append(s.vals, val)
		s.prev = append(s.prev, -1)
		s.next = append(s.next, -1)
	}
	s.index[key] = slot
	s.linkFront(slot)
	s.size++
}

func (s *shard) get(key []byte) (string, bool) {
	s.mu.Lock()
	slot, ok := s.index[string(key)]
	if ok {
		s.moveToFront(slot)
		val := s.vals[slot]
		s.mu.Unlock()
		return val, true
	}
	s.mu.Unlock()
	return "", false
}

func (s *shard) set(key []byte, val string) {
	s.mu.Lock()
	if slot, ok := s.index[string(key)]; ok {
		s.vals[slot] = val
		s.moveToFront(slot)
		s.mu.Unlock()
		return
	}
	s.insertNewLocked(string(key), val)
	s.mu.Unlock()
}

func (s *shard) del(key []byte) int64 {
	s.mu.Lock()
	if slot, ok := s.index[string(key)]; ok {
		delete(s.index, s.keys[slot])
		s.unlink(slot)
		s.keys[slot] = ""
		s.vals[slot] = ""
		s.free = append(s.free, slot)
		s.size--
		s.mu.Unlock()
		return 1
	}
	s.mu.Unlock()
	return 0
}

func (s *shard) incr(key []byte) (int64, bool) {
	s.mu.Lock()
	if slot, ok := s.index[string(key)]; ok {
		cur, ok2 := parseI64Strict(s.vals[slot])
		if !ok2 || cur == math.MaxInt64 {
			s.mu.Unlock()
			return 0, false
		}
		nxt := cur + 1
		s.vals[slot] = strconv.FormatInt(nxt, 10)
		s.moveToFront(slot)
		s.mu.Unlock()
		return nxt, true
	}
	s.insertNewLocked(string(key), "1")
	s.mu.Unlock()
	return 1, true
}

func (s *shard) dbsize() int64 {
	s.mu.Lock()
	n := int64(s.size)
	s.mu.Unlock()
	return n
}

func (s *shard) flush() {
	s.mu.Lock()
	clear(s.index)
	s.keys = s.keys[:0]
	s.vals = s.vals[:0]
	s.prev = s.prev[:0]
	s.next = s.next[:0]
	s.free = s.free[:0]
	s.head = -1
	s.tail = -1
	s.size = 0
	s.mu.Unlock()
}

type kvStore struct {
	shards [numShards]shard
}

func newStore(maxKeys int) *kvStore {
	perShard := maxKeys / numShards
	if perShard < 1 {
		perShard = 1
	}
	st := &kvStore{}
	for i := range st.shards {
		st.shards[i].init(perShard)
	}
	return st
}

func (st *kvStore) dbsize() int64 {
	var total int64
	for i := range st.shards {
		total += st.shards[i].dbsize()
	}
	return total
}

func (st *kvStore) flush() {
	for i := range st.shards {
		st.shards[i].flush()
	}
}

func findCRLF(buf []byte, start int) int {
	limit := len(buf) - 1
	for i := start; i < limit; i++ {
		if buf[i] == '\r' && buf[i+1] == '\n' {
			return i
		}
	}
	return -1
}

func parseNonneg(buf []byte) int {
	if len(buf) == 0 {
		return -1
	}
	v := 0
	for _, c := range buf {
		if c < '0' || c > '9' {
			return -1
		}
		if v > 100000000 {
			return -1
		}
		v = v*10 + int(c-'0')
	}
	return v
}

func toUpperASCII(b byte) byte {
	if b >= 'a' && b <= 'z' {
		return b - 32
	}
	return b
}

func classifyCmd(b []byte) int {
	switch len(b) {
	case 3:
		b0, b1, b2 := toUpperASCII(b[0]), toUpperASCII(b[1]), toUpperASCII(b[2])
		if b0 == 'G' && b1 == 'E' && b2 == 'T' {
			return 1
		}
		if b0 == 'S' && b1 == 'E' && b2 == 'T' {
			return 2
		}
		if b0 == 'D' && b1 == 'E' && b2 == 'L' {
			return 3
		}
	case 4:
		b0, b1, b2, b3 := toUpperASCII(b[0]), toUpperASCII(b[1]), toUpperASCII(b[2]), toUpperASCII(b[3])
		if b0 == 'I' && b1 == 'N' && b2 == 'C' && b3 == 'R' {
			return 4
		}
		if b0 == 'P' && b1 == 'I' && b2 == 'N' && b3 == 'G' {
			return 5
		}
	case 6:
		if toUpperASCII(b[0]) == 'D' && toUpperASCII(b[1]) == 'B' &&
			toUpperASCII(b[2]) == 'S' && toUpperASCII(b[3]) == 'I' &&
			toUpperASCII(b[4]) == 'Z' && toUpperASCII(b[5]) == 'E' {
			return 6
		}
	case 8:
		if toUpperASCII(b[0]) == 'F' && toUpperASCII(b[1]) == 'L' &&
			toUpperASCII(b[2]) == 'U' && toUpperASCII(b[3]) == 'S' &&
			toUpperASCII(b[4]) == 'H' && toUpperASCII(b[5]) == 'A' &&
			toUpperASCII(b[6]) == 'L' && toUpperASCII(b[7]) == 'L' {
			return 7
		}
	}
	return 0
}

func appendBulk(out []byte, val string) []byte {
	out = append(out, '$')
	out = strconv.AppendInt(out, int64(len(val)), 10)
	out = append(out, '\r', '\n')
	out = append(out, val...)
	out = append(out, '\r', '\n')
	return out
}

func appendBulkBytes(out []byte, val []byte) []byte {
	out = append(out, '$')
	out = strconv.AppendInt(out, int64(len(val)), 10)
	out = append(out, '\r', '\n')
	out = append(out, val...)
	out = append(out, '\r', '\n')
	return out
}

func appendIntReply(out []byte, val int64) []byte {
	out = append(out, ':')
	out = strconv.AppendInt(out, val, 10)
	out = append(out, '\r', '\n')
	return out
}

func processBuffer(buf []byte, store *kvStore, out []byte) (int, []byte, bool) {
	pos := 0
	n := len(buf)
	for pos < n {
		if buf[pos] != '*' {
			return 0, out, false
		}
		lineEnd := findCRLF(buf, pos+1)
		if lineEnd < 0 {
			break
		}
		argc := parseNonneg(buf[pos+1 : lineEnd])
		if argc <= 0 || argc > 8 {
			return 0, out, false
		}
		cur := lineEnd + 2
		var a0, a1, a2 []byte
		incomplete := false
		for ai := 0; ai < argc; ai++ {
			if cur >= n {
				incomplete = true
				break
			}
			if buf[cur] != '$' {
				return 0, out, false
			}
			blEnd := findCRLF(buf, cur+1)
			if blEnd < 0 {
				incomplete = true
				break
			}
			blen := parseNonneg(buf[cur+1 : blEnd])
			if blen < 0 || blen > maxBulkLen {
				return 0, out, false
			}
			pStart := blEnd + 2
			pEnd := pStart + blen
			if pEnd+2 > n {
				incomplete = true
				break
			}
			if buf[pEnd] != '\r' || buf[pEnd+1] != '\n' {
				return 0, out, false
			}
			switch ai {
			case 0:
				a0 = buf[pStart:pEnd]
			case 1:
				a1 = buf[pStart:pEnd]
			case 2:
				a2 = buf[pStart:pEnd]
			}
			cur = pEnd + 2
		}
		if incomplete {
			break
		}

		switch classifyCmd(a0) {
		case 1: // GET
			if argc != 2 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else if val, ok := store.shards[shardIndex(a1)].get(a1); ok {
				out = appendBulk(out, val)
			} else {
				out = append(out, "$-1\r\n"...)
			}
		case 2: // SET
			if argc != 3 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else {
				store.shards[shardIndex(a1)].set(a1, string(a2))
				out = append(out, "+OK\r\n"...)
			}
		case 3: // DEL
			if argc != 2 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else {
				out = appendIntReply(out, store.shards[shardIndex(a1)].del(a1))
			}
		case 4: // INCR
			if argc != 2 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else if val, ok := store.shards[shardIndex(a1)].incr(a1); ok {
				out = appendIntReply(out, val)
			} else {
				out = append(out, "-ERR value is not an integer or out of range\r\n"...)
			}
		case 5: // PING
			if argc == 1 {
				out = append(out, "+PONG\r\n"...)
			} else if argc == 2 {
				out = appendBulkBytes(out, a1)
			} else {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			}
		case 6: // DBSIZE
			if argc != 1 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else {
				out = appendIntReply(out, store.dbsize())
			}
		case 7: // FLUSHALL
			if argc != 1 {
				out = append(out, "-ERR wrong number of arguments\r\n"...)
			} else {
				store.flush()
				out = append(out, "+OK\r\n"...)
			}
		default:
			out = append(out, "-ERR unknown command\r\n"...)
		}
		pos = cur
	}
	return pos, out, true
}

func writeAll(conn net.Conn, data []byte) error {
	for len(data) > 0 {
		n, err := conn.Write(data)
		if err != nil {
			return err
		}
		data = data[n:]
	}
	return nil
}

func serveClient(conn net.Conn, store *kvStore) {
	defer conn.Close()
	if tc, ok := conn.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
	}
	inBuf := make([]byte, readChunk)
	outBuf := make([]byte, 0, readChunk)
	have := 0
	for {
		if have == len(inBuf) {
			if len(inBuf) >= maxBulkLen*2 {
				return
			}
			grown := make([]byte, len(inBuf)*2)
			copy(grown, inBuf[:have])
			inBuf = grown
		}
		n, err := conn.Read(inBuf[have:])
		if n > 0 {
			have += n
			outBuf = outBuf[:0]
			consumed, nextOut, ok := processBuffer(inBuf[:have], store, outBuf)
			outBuf = nextOut
			if !ok {
				return
			}
			if consumed > 0 {
				if consumed < have {
					copy(inBuf, inBuf[consumed:have])
				}
				have -= consumed
			}
			if len(outBuf) > 0 {
				if werr := writeAll(conn, outBuf); werr != nil {
					return
				}
			}
		}
		if err != nil {
			if err != io.EOF {
				return
			}
			return
		}
	}
}

func main() {
	port := defaultPort
	maxKeys := defaultMaxKeys
	if len(os.Args) > 1 {
		if p, err := strconv.Atoi(os.Args[1]); err == nil && p > 0 {
			port = p
		}
	}
	if len(os.Args) > 2 {
		if m, err := strconv.Atoi(os.Args[2]); err == nil && m > 0 {
			maxKeys = m
		}
	}
	store := newStore(maxKeys)
	ln, err := net.Listen("tcp", fmt.Sprintf("127.0.0.1:%d", port))
	if err != nil {
		fmt.Fprintf(os.Stderr, "listen failed: %v\n", err)
		os.Exit(1)
	}
	fmt.Printf("kv_server listening on 127.0.0.1:%d max_keys=%d\n", port, maxKeys)
	for {
		conn, err := ln.Accept()
		if err != nil {
			continue
		}
		go serveClient(conn, store)
	}
}
