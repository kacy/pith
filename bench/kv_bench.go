// RESP2 conformance verifier and Zipfian pipelined load generator for
// bench/kv_server.{pith,go} and bench/kv_server_rust.
//
// Usage:
//
//	go build -o kv_bench bench/kv_bench.go
//	./kv_bench --addr 127.0.0.1:18379 --verify --max-keys 65536
//	./kv_bench --addr 127.0.0.1:18379 --conns 64 --pipeline 16 --duration 5s --warmup 1s --server-pid 12345
package main

import (
	"bufio"
	"bytes"
	"flag"
	"fmt"
	"io"
	"math/rand"
	"net"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const numShards = 64

func shardIndex(key string) int {
	var h uint32 = 2166136261
	for i := 0; i < len(key); i++ {
		h ^= uint32(key[i])
		h *= 16777619
	}
	return int(h & (numShards - 1))
}

func appendCmd(dst []byte, parts ...string) []byte {
	dst = append(dst, '*')
	dst = strconv.AppendInt(dst, int64(len(parts)), 10)
	dst = append(dst, '\r', '\n')
	for _, p := range parts {
		dst = append(dst, '$')
		dst = strconv.AppendInt(dst, int64(len(p)), 10)
		dst = append(dst, '\r', '\n')
		dst = append(dst, p...)
		dst = append(dst, '\r', '\n')
	}
	return dst
}

type respReply struct {
	kind byte   // '+', '-', ':', '$'
	str  string // line or bulk payload
	nilB bool   // true for $-1
}

func readReply(r *bufio.Reader) (respReply, error) {
	line, err := r.ReadSlice('\n')
	if err != nil {
		return respReply{}, err
	}
	if len(line) < 3 || line[len(line)-2] != '\r' {
		return respReply{}, fmt.Errorf("malformed resp line: %q", line)
	}
	kind := line[0]
	body := string(line[1 : len(line)-2])
	switch kind {
	case '+', '-', ':':
		return respReply{kind: kind, str: body}, nil
	case '$':
		n, err := strconv.Atoi(body)
		if err != nil {
			return respReply{}, fmt.Errorf("bad bulk len %q: %w", body, err)
		}
		if n < 0 {
			return respReply{kind: '$', nilB: true}, nil
		}
		buf := make([]byte, n+2)
		if _, err := io.ReadFull(r, buf); err != nil {
			return respReply{}, err
		}
		if buf[n] != '\r' || buf[n+1] != '\n' {
			return respReply{}, fmt.Errorf("bulk missing CRLF")
		}
		return respReply{kind: '$', str: string(buf[:n])}, nil
	default:
		return respReply{}, fmt.Errorf("unknown resp prefix %q", kind)
	}
}

// Fast zero-alloc reply validator used on the measured load-generation hot path.
func skipAndCheckReply(r *bufio.Reader, expected byte, scratch *[]byte) error {
	line, err := r.ReadSlice('\n')
	if err != nil {
		return err
	}
	if len(line) < 3 || line[len(line)-2] != '\r' {
		return fmt.Errorf("malformed resp line")
	}
	kind := line[0]
	if kind != expected {
		return fmt.Errorf("expected reply %q, got %q (%q)", expected, kind, string(line))
	}
	if kind == '+' {
		if !bytes.Equal(line[1:len(line)-2], []byte("OK")) {
			return fmt.Errorf("unexpected status: %q", string(line))
		}
		return nil
	}
	if kind == ':' {
		return nil
	}
	if kind == '$' {
		b := line[1 : len(line)-2]
		if len(b) == 2 && b[0] == '-' && b[1] == '1' {
			return nil
		}
		n := 0
		for _, c := range b {
			if c < '0' || c > '9' {
				return fmt.Errorf("bad bulk len: %q", string(b))
			}
			n = n*10 + int(c-'0')
		}
		need := n + 2
		if cap(*scratch) < need {
			*scratch = make([]byte, need)
		}
		buf := (*scratch)[:need]
		if _, err := io.ReadFull(r, buf); err != nil {
			return err
		}
		if buf[n] != '\r' || buf[n+1] != '\n' {
			return fmt.Errorf("bulk missing CRLF")
		}
		return nil
	}
	return fmt.Errorf("unexpected expected kind %q", expected)
}

func dialServer(addr string) (net.Conn, error) {
	var lastErr error
	for i := 0; i < 100; i++ {
		c, err := net.DialTimeout("tcp", addr, 2*time.Second)
		if err == nil {
			if tc, ok := c.(*net.TCPConn); ok {
				_ = tc.SetNoDelay(true)
			}
			return c, nil
		}
		lastErr = err
		time.Sleep(20 * time.Millisecond)
	}
	return nil, lastErr
}

func execOne(c net.Conn, r *bufio.Reader, parts ...string) (respReply, error) {
	pkt := appendCmd(nil, parts...)
	if _, err := c.Write(pkt); err != nil {
		return respReply{}, err
	}
	return readReply(r)
}

func assertEq(cond bool, msg string) {
	if !cond {
		fmt.Fprintf(os.Stderr, "VERIFY FAILED: %s\n", msg)
		os.Exit(1)
	}
}

func runVerify(addr string, maxKeys int) {
	c, err := dialServer(addr)
	if err != nil {
		fmt.Fprintf(os.Stderr, "dial failed: %v\n", err)
		os.Exit(1)
	}
	defer c.Close()
	r := bufio.NewReaderSize(c, 16384)

	rep, err := execOne(c, r, "FLUSHALL")
	assertEq(err == nil && rep.kind == '+' && rep.str == "OK", "FLUSHALL")

	rep, err = execOne(c, r, "PING")
	assertEq(err == nil && rep.kind == '+' && rep.str == "PONG", "PING")

	rep, err = execOne(c, r, "ping", "hello-kv")
	assertEq(err == nil && rep.kind == '$' && !rep.nilB && rep.str == "hello-kv", "PING echo")

	rep, err = execOne(c, r, "GET", "missing")
	assertEq(err == nil && rep.kind == '$' && rep.nilB, "GET missing")

	rep, err = execOne(c, r, "SET", "alpha", "first")
	assertEq(err == nil && rep.kind == '+' && rep.str == "OK", "SET alpha")

	rep, err = execOne(c, r, "gEt", "alpha")
	assertEq(err == nil && rep.kind == '$' && rep.str == "first", "GET alpha")

	rep, err = execOne(c, r, "sEt", "alpha", "second-val")
	assertEq(err == nil && rep.kind == '+' && rep.str == "OK", "SET overwrite")

	rep, err = execOne(c, r, "GET", "alpha")
	assertEq(err == nil && rep.kind == '$' && rep.str == "second-val", "GET overwrite")

	rep, err = execOne(c, r, "DBSIZE")
	assertEq(err == nil && rep.kind == ':' && rep.str == "1", "DBSIZE == 1")

	rep, err = execOne(c, r, "DEL", "alpha")
	assertEq(err == nil && rep.kind == ':' && rep.str == "1", "DEL hit")

	rep, err = execOne(c, r, "DEL", "alpha")
	assertEq(err == nil && rep.kind == ':' && rep.str == "0", "DEL miss")

	rep, err = execOne(c, r, "GET", "alpha")
	assertEq(err == nil && rep.kind == '$' && rep.nilB, "GET after DEL")

	// INCR tests: missing, increment, negative, non-int error, i64::MAX overflow error.
	rep, err = execOne(c, r, "INCR", "counter")
	assertEq(err == nil && rep.kind == ':' && rep.str == "1", "INCR missing -> 1")
	rep, err = execOne(c, r, "INCR", "counter")
	assertEq(err == nil && rep.kind == ':' && rep.str == "2", "INCR -> 2")
	rep, err = execOne(c, r, "GET", "counter")
	assertEq(err == nil && rep.kind == '$' && rep.str == "2", "GET counter == 2")

	rep, err = execOne(c, r, "SET", "neg", "-5")
	assertEq(err == nil && rep.kind == '+', "SET neg")
	rep, err = execOne(c, r, "INCR", "neg")
	assertEq(err == nil && rep.kind == ':' && rep.str == "-4", "INCR -5 -> -4")

	rep, err = execOne(c, r, "SET", "badint", "notanint")
	assertEq(err == nil && rep.kind == '+', "SET badint")
	rep, err = execOne(c, r, "INCR", "badint")
	assertEq(err == nil && rep.kind == '-', "INCR non-integer -> -ERR")

	rep, err = execOne(c, r, "SET", "maxint", "9223372036854775807")
	assertEq(err == nil && rep.kind == '+', "SET maxint")
	rep, err = execOne(c, r, "INCR", "maxint")
	assertEq(err == nil && rep.kind == '-', "INCR i64::MAX -> -ERR")

	// Partial-write / pipelined framing check (split across awkward byte boundaries).
	var batch []byte
	batch = appendCmd(batch, "SET", "pipe1", "value-one")
	batch = appendCmd(batch, "GET", "pipe1")
	batch = appendCmd(batch, "INCR", "pipe_cnt")
	batch = appendCmd(batch, "DEL", "pipe1")
	for off := 0; off < len(batch); off += 3 {
		end := off + 3
		if end > len(batch) {
			end = len(batch)
		}
		_, err = c.Write(batch[off:end])
		assertEq(err == nil, "split write")
	}
	r1, e1 := readReply(r)
	r2, e2 := readReply(r)
	r3, e3 := readReply(r)
	r4, e4 := readReply(r)
	assertEq(e1 == nil && r1.kind == '+' && r1.str == "OK", "pipe1 SET")
	assertEq(e2 == nil && r2.kind == '$' && r2.str == "value-one", "pipe1 GET")
	assertEq(e3 == nil && r3.kind == ':' && r3.str == "1", "pipe_cnt INCR")
	assertEq(e4 == nil && r4.kind == ':' && r4.str == "1", "pipe1 DEL")

	// Exact per-shard LRU eviction check on shard 0.
	rep, err = execOne(c, r, "FLUSHALL")
	assertEq(err == nil && rep.kind == '+', "FLUSHALL before LRU test")
	perShard := maxKeys / numShards
	if perShard < 1 {
		perShard = 1
	}
	shard0Keys := make([]string, 0, perShard+1)
	for i := 0; len(shard0Keys) < perShard+1; i++ {
		k := fmt.Sprintf("lru:%d", i)
		if shardIndex(k) == 0 {
			shard0Keys = append(shard0Keys, k)
		}
	}
	// Fill shard 0 to capacity using pipelined SETs.
	var fill []byte
	for i := 0; i < perShard; i++ {
		fill = appendCmd(fill, "SET", shard0Keys[i], fmt.Sprintf("v%d", i))
	}
	_, err = c.Write(fill)
	assertEq(err == nil, "LRU fill write")
	for i := 0; i < perShard; i++ {
		rep, err = readReply(r)
		assertEq(err == nil && rep.kind == '+', "LRU fill ack")
	}
	if perShard >= 2 {
		// Touch oldest key shard0Keys[0] via GET so shard0Keys[1] becomes LRU victim.
		rep, err = execOne(c, r, "GET", shard0Keys[0])
		assertEq(err == nil && rep.kind == '$' && rep.str == "v0", "LRU touch oldest")
		// Insert one more key into shard 0 -> must evict shard0Keys[1], keep shard0Keys[0].
		rep, err = execOne(c, r, "SET", shard0Keys[perShard], "vnew")
		assertEq(err == nil && rep.kind == '+', "LRU overflow SET")

		rep, err = execOne(c, r, "GET", shard0Keys[1])
		assertEq(err == nil && rep.kind == '$' && rep.nilB, "LRU victim shard0Keys[1] must be evicted")

		rep, err = execOne(c, r, "GET", shard0Keys[0])
		assertEq(err == nil && rep.kind == '$' && rep.str == "v0", "LRU promoted shard0Keys[0] must survive")

		rep, err = execOne(c, r, "GET", shard0Keys[perShard])
		assertEq(err == nil && rep.kind == '$' && rep.str == "vnew", "LRU newly inserted key must exist")

		rep, err = execOne(c, r, "DBSIZE")
		assertEq(err == nil && rep.kind == ':' && rep.str == strconv.Itoa(perShard), "LRU DBSIZE must stay capped at perShard")
	}

	rep, err = execOne(c, r, "FLUSHALL")
	assertEq(err == nil && rep.kind == '+', "FLUSHALL cleanup")
	fmt.Println("verify ok")
}

func sampleProcMemoryMB(pid int) (rssMB, hwmMB float64) {
	if pid <= 0 {
		return 0, 0
	}
	data, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", pid))
	if err != nil {
		return 0, 0
	}
	for _, line := range strings.Split(string(data), "\n") {
		if strings.HasPrefix(line, "VmRSS:") {
			fields := strings.Fields(line)
			if len(fields) >= 2 {
				if kb, err := strconv.ParseFloat(fields[1], 64); err == nil {
					rssMB = kb / 1024.0
				}
			}
		} else if strings.HasPrefix(line, "VmHWM:") {
			fields := strings.Fields(line)
			if len(fields) >= 2 {
				if kb, err := strconv.ParseFloat(fields[1], 64); err == nil {
					hwmMB = kb / 1024.0
				}
			}
		}
	}
	return rssMB, hwmMB
}

func prepopulate(addr string, keys []string, val string, count int) error {
	c, err := dialServer(addr)
	if err != nil {
		return err
	}
	defer c.Close()
	r := bufio.NewReaderSize(c, 32768)
	rep, err := execOne(c, r, "FLUSHALL")
	if err != nil || rep.kind != '+' {
		return fmt.Errorf("flushall failed: %v", err)
	}
	const batchSize = 64
	var pkt []byte
	var scratch []byte
	for start := 0; start < count; start += batchSize {
		end := start + batchSize
		if end > count {
			end = count
		}
		pkt = pkt[:0]
		for i := start; i < end; i++ {
			pkt = appendCmd(pkt, "SET", keys[i], val)
		}
		if _, err := c.Write(pkt); err != nil {
			return err
		}
		for i := start; i < end; i++ {
			if err := skipAndCheckReply(r, '+', &scratch); err != nil {
				return err
			}
		}
	}
	return nil
}

func main() {
	addr := flag.String("addr", "127.0.0.1:18379", "server address")
	verify := flag.Bool("verify", false, "run protocol and LRU conformance suite")
	conns := flag.Int("conns", 32, "concurrent client connections")
	pipeline := flag.Int("pipeline", 1, "commands per pipelined write batch")
	duration := flag.Duration("duration", 5*time.Second, "measured duration")
	warmup := flag.Duration("warmup", 1*time.Second, "warmup duration")
	keyCount := flag.Int("keys", 100000, "distinct keyspace size")
	maxKeys := flag.Int("max-keys", 65536, "server max_keys (for verify/prepop)")
	valSize := flag.Int("val-size", 64, "value payload bytes")
	serverPID := flag.Int("server-pid", 0, "server PID for /proc RSS sampling")
	flag.Parse()

	if *verify {
		runVerify(*addr, *maxKeys)
		return
	}

	// Precompute key strings and value payload once so client CPU measures the
	// server rather than fmt.Sprintf.
	keys := make([]string, *keyCount)
	for i := range keys {
		keys[i] = fmt.Sprintf("k:%08d", i)
	}
	ctrCount := *keyCount / 10
	if ctrCount < 64 {
		ctrCount = 64
	}
	ctrs := make([]string, ctrCount)
	for i := range ctrs {
		ctrs[i] = fmt.Sprintf("c:%08d", i)
	}
	valPayload := strings.Repeat("v", *valSize)

	// Precompute a deterministic Zipfian operation stream (262,144 entries,
	// power-of-two mask) so client workers spend zero CPU in math.Exp/Log during
	// the measured window.
	const opTableLen = 262144
	const opTableMask = opTableLen - 1
	type opSpec struct {
		op  uint8 // 0=GET, 1=SET, 2=INCR, 3=DEL
		idx uint32
	}
	opTable := make([]opSpec, opTableLen)
	{
		rng := rand.New(rand.NewSource(20261210))
		zipf := rand.NewZipf(rng, 1.05, 1.0, uint64(*keyCount-1))
		ctrZipf := rand.NewZipf(rng, 1.05, 1.0, uint64(ctrCount-1))
		for i := range opTable {
			roll := rng.Intn(100)
			if roll < 80 {
				opTable[i] = opSpec{op: 0, idx: uint32(zipf.Uint64())}
			} else if roll < 90 {
				opTable[i] = opSpec{op: 1, idx: uint32(zipf.Uint64())}
			} else if roll < 95 {
				opTable[i] = opSpec{op: 2, idx: uint32(ctrZipf.Uint64())}
			} else {
				opTable[i] = opSpec{op: 3, idx: uint32(zipf.Uint64())}
			}
		}
	}

	// Pre-encode single-command RESP2 frames for GET/SET/INCR/DEL per key so the
	// load generator is never the bottleneck even at 20M+ ops/sec.
	getCmds := make([][]byte, *keyCount)
	setCmds := make([][]byte, *keyCount)
	delCmds := make([][]byte, *keyCount)
	for i := range keys {
		getCmds[i] = appendCmd(nil, "GET", keys[i])
		setCmds[i] = appendCmd(nil, "SET", keys[i], valPayload)
		delCmds[i] = appendCmd(nil, "DEL", keys[i])
	}
	incrCmds := make([][]byte, ctrCount)
	for i := range ctrs {
		incrCmds[i] = appendCmd(nil, "INCR", ctrs[i])
	}

	prepopN := *maxKeys
	if prepopN > *keyCount {
		prepopN = *keyCount
	}
	if err := prepopulate(*addr, keys, valPayload, prepopN); err != nil {
		fmt.Fprintf(os.Stderr, "prepopulate failed: %v\n", err)
		os.Exit(1)
	}

	var stopFlag atomic.Int32
	var measureFlag atomic.Int32
	var totalOps atomic.Int64
	var totalErrs atomic.Int64

	perWorkerSamples := make([][]int64, *conns)
	var readyWG sync.WaitGroup
	var doneWG sync.WaitGroup
	startCh := make(chan struct{})

	for w := 0; w < *conns; w++ {
		readyWG.Add(1)
		doneWG.Add(1)
		go func(id int) {
			defer doneWG.Done()
			c, err := dialServer(*addr)
			if err != nil {
				totalErrs.Add(1)
				readyWG.Done()
				return
			}
			defer c.Close()
			r := bufio.NewReaderSize(c, 32768)
			rng := rand.New(rand.NewSource(int64(42 + id*7919)))
			cursor := uint32((id * 4099) & opTableMask)

			P := *pipeline
			pkt := make([]byte, 0, P*128)
			expected := make([]byte, P)
			var scratch []byte
			// Reservoir of up to 8192 latency samples per worker (in nanoseconds).
			const maxSamples = 8192
			samples := make([]int64, 0, maxSamples)
			var batchCount int64

			readyWG.Done()
			<-startCh

			for stopFlag.Load() == 0 {
				pkt = pkt[:0]
				for i := 0; i < P; i++ {
					sp := opTable[cursor]
					cursor = (cursor + 1) & opTableMask
					switch sp.op {
					case 0:
						pkt = append(pkt, getCmds[sp.idx]...)
						expected[i] = '$'
					case 1:
						pkt = append(pkt, setCmds[sp.idx]...)
						expected[i] = '+'
					case 2:
						pkt = append(pkt, incrCmds[sp.idx]...)
						expected[i] = ':'
					default:
						pkt = append(pkt, delCmds[sp.idx]...)
						expected[i] = ':'
					}
				}
				measuring := measureFlag.Load() != 0
				var t0 time.Time
				if measuring {
					t0 = time.Now()
				}
				if _, err := c.Write(pkt); err != nil {
					totalErrs.Add(1)
					return
				}
				for i := 0; i < P; i++ {
					if err := skipAndCheckReply(r, expected[i], &scratch); err != nil {
						totalErrs.Add(1)
						return
					}
				}
				if measuring {
					dt := time.Since(t0).Nanoseconds()
					totalOps.Add(int64(P))
					batchCount++
					if len(samples) < maxSamples {
						samples = append(samples, dt)
					} else {
						j := rng.Int63n(batchCount)
						if j < maxSamples {
							samples[j] = dt
						}
					}
				}
			}
			perWorkerSamples[id] = samples
		}(w)
	}

	readyWG.Wait()
	close(startCh)

	if *warmup > 0 {
		time.Sleep(*warmup)
	}
	measureFlag.Store(1)
	tStart := time.Now()
	time.Sleep(*duration)
	elapsed := time.Since(tStart)
	stopFlag.Store(1)
	doneWG.Wait()

	rssMB, hwmMB := sampleProcMemoryMB(*serverPID)

	// Query final DBSIZE.
	var dbsize int64 = -1
	if c, err := dialServer(*addr); err == nil {
		r := bufio.NewReaderSize(c, 4096)
		if rep, err := execOne(c, r, "DBSIZE"); err == nil && rep.kind == ':' {
			dbsize, _ = strconv.ParseInt(rep.str, 10, 64)
		}
		c.Close()
	}

	all := make([]int64, 0, *conns*2048)
	for _, s := range perWorkerSamples {
		all = append(all, s...)
	}
	sort.Slice(all, func(i, j int) bool { return all[i] < all[j] })
	pct := func(p float64) float64 {
		if len(all) == 0 {
			return 0
		}
		idx := int(float64(len(all)-1) * p)
		return float64(all[idx]) / 1000.0
	}

	ops := totalOps.Load()
	errs := totalErrs.Load()
	opsPerSec := float64(ops) / elapsed.Seconds()
	fmt.Printf(
		"ops_per_sec=%.0f total_ops=%d errors=%d p50_us=%.1f p95_us=%.1f p99_us=%.1f rss_mb=%.1f hwm_mb=%.1f dbsize=%d\n",
		opsPerSec, ops, errs, pct(0.50), pct(0.95), pct(0.99), rssMB, hwmMB, dbsize,
	)
	if errs > 0 {
		os.Exit(1)
	}
}
