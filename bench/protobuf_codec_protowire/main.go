// protobuf_codec: go counterpart of bench/protobuf_codec.pith.
//
// uses google.golang.org/protobuf/encoding/protowire directly — the exact wire
// layer underneath generated protobuf codecs in go, matching std.protobuf's
// wire reader/writer API.
//
// build: (cd bench/protobuf_codec_protowire && go build -o ../protobuf_codec_go .)
// run:   ./protobuf_codec_go <encode|decode> <rounds>
package main

import (
	"fmt"
	"math"
	"os"
	"strconv"

	"google.golang.org/protobuf/encoding/protowire"
)

type SpanMeta struct {
	Key     string
	Value   string
	Version int64
}

type TelemetrySpan struct {
	ID          int64
	TraceID     string
	Service     string
	TimestampNs uint64
	Delta       int64
	Ok          bool
	Score       float64
	Payload     []byte
	Samples     []int64
	Meta        SpanMeta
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

func makePayload(seed int) []byte {
	out := make([]byte, 64)
	for j := 0; j < 64; j++ {
		out[j] = byte((seed + j*17) % 251)
	}
	return out
}

func makeSpans() []TelemetrySpan {
	services := []string{"gateway", "ledger", "billing", "catalog"}
	metaKeys := []string{"env", "shard", "tier", "region"}
	metaVals := []string{"prod-us", "shard-04", "tier-1", "eu-west"}
	spans := make([]TelemetrySpan, 64)
	for i := 0; i < 64; i++ {
		delta := int64(i*13 + 5)
		if i%2 == 1 {
			delta = -delta
		}
		spans[i] = TelemetrySpan{
			ID:          int64(100000 + i),
			TraceID:     "trace-0000" + strconv.Itoa(1000+i) + "-abcdef",
			Service:     services[i%4],
			TimestampNs: uint64(1700000000000000000 + i*1337),
			Delta:       delta,
			Ok:          i%3 != 0,
			Score:       float64((i%100)+1) * 0.25,
			Payload:     makePayload(i),
			Samples: []int64{
				int64(10 + i),
				int64(200 + i*3),
				int64(4096 + i*7),
				int64(131072 + i*11),
				int64(1 + (i % 5)),
				int64(50 + i*2),
				int64(999 + i*5),
				int64(65536 + i*9),
			},
			Meta: SpanMeta{
				Key:     metaKeys[i%4],
				Value:   metaVals[i%4],
				Version: int64((i % 9) + 1),
			},
		}
	}
	return spans
}

func encodeSpan(s *TelemetrySpan) []byte {
	var meta []byte
	meta = protowire.AppendTag(meta, 1, protowire.BytesType)
	meta = protowire.AppendString(meta, s.Meta.Key)
	meta = protowire.AppendTag(meta, 2, protowire.BytesType)
	meta = protowire.AppendString(meta, s.Meta.Value)
	meta = protowire.AppendTag(meta, 3, protowire.VarintType)
	meta = protowire.AppendVarint(meta, uint64(s.Meta.Version))

	var packed []byte
	for _, v := range s.Samples {
		packed = protowire.AppendVarint(packed, uint64(v))
	}

	b := make([]byte, 0, 256)
	b = protowire.AppendTag(b, 1, protowire.VarintType)
	b = protowire.AppendVarint(b, uint64(s.ID))
	b = protowire.AppendTag(b, 2, protowire.BytesType)
	b = protowire.AppendString(b, s.TraceID)
	b = protowire.AppendTag(b, 3, protowire.BytesType)
	b = protowire.AppendString(b, s.Service)
	b = protowire.AppendTag(b, 4, protowire.Fixed64Type)
	b = protowire.AppendFixed64(b, s.TimestampNs)
	b = protowire.AppendTag(b, 5, protowire.VarintType)
	b = protowire.AppendVarint(b, protowire.EncodeZigZag(s.Delta))
	if s.Ok {
		b = protowire.AppendTag(b, 6, protowire.VarintType)
		b = protowire.AppendVarint(b, 1)
	}
	b = protowire.AppendTag(b, 7, protowire.Fixed64Type)
	b = protowire.AppendFixed64(b, math.Float64bits(s.Score))
	b = protowire.AppendTag(b, 8, protowire.BytesType)
	b = protowire.AppendBytes(b, s.Payload)
	b = protowire.AppendTag(b, 9, protowire.BytesType)
	b = protowire.AppendBytes(b, packed)
	b = protowire.AppendTag(b, 10, protowire.BytesType)
	b = protowire.AppendBytes(b, meta)
	return b
}

func decodeMeta(b []byte) SpanMeta {
	var m SpanMeta
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			panic("bad meta tag")
		}
		b = b[n:]
		switch {
		case num == 1 && typ == protowire.BytesType:
			v, mlen := protowire.ConsumeString(b)
			b = b[mlen:]
			m.Key = v
		case num == 2 && typ == protowire.BytesType:
			v, mlen := protowire.ConsumeString(b)
			b = b[mlen:]
			m.Value = v
		case num == 3 && typ == protowire.VarintType:
			v, mlen := protowire.ConsumeVarint(b)
			b = b[mlen:]
			m.Version = int64(v)
		default:
			mlen := protowire.ConsumeFieldValue(num, typ, b)
			b = b[mlen:]
		}
	}
	return m
}

func decodeSpan(b []byte) TelemetrySpan {
	var s TelemetrySpan
	for len(b) > 0 {
		num, typ, n := protowire.ConsumeTag(b)
		if n < 0 {
			panic("bad tag")
		}
		b = b[n:]
		switch {
		case num == 1 && typ == protowire.VarintType:
			v, m := protowire.ConsumeVarint(b)
			b = b[m:]
			s.ID = int64(v)
		case num == 2 && typ == protowire.BytesType:
			v, m := protowire.ConsumeString(b)
			b = b[m:]
			s.TraceID = v
		case num == 3 && typ == protowire.BytesType:
			v, m := protowire.ConsumeString(b)
			b = b[m:]
			s.Service = v
		case num == 4 && typ == protowire.Fixed64Type:
			v, m := protowire.ConsumeFixed64(b)
			b = b[m:]
			s.TimestampNs = v
		case num == 5 && typ == protowire.VarintType:
			v, m := protowire.ConsumeVarint(b)
			b = b[m:]
			s.Delta = protowire.DecodeZigZag(v)
		case num == 6 && typ == protowire.VarintType:
			v, m := protowire.ConsumeVarint(b)
			b = b[m:]
			s.Ok = v != 0
		case num == 7 && typ == protowire.Fixed64Type:
			v, m := protowire.ConsumeFixed64(b)
			b = b[m:]
			s.Score = math.Float64frombits(v)
		case num == 8 && typ == protowire.BytesType:
			v, m := protowire.ConsumeBytes(b)
			b = b[m:]
			cp := make([]byte, len(v))
			copy(cp, v)
			s.Payload = cp
		case num == 9 && typ == protowire.BytesType:
			raw, m := protowire.ConsumeBytes(b)
			b = b[m:]
			var vals []int64
			for len(raw) > 0 {
				v, k := protowire.ConsumeVarint(raw)
				raw = raw[k:]
				vals = append(vals, int64(v))
			}
			s.Samples = vals
		case num == 10 && typ == protowire.BytesType:
			raw, m := protowire.ConsumeBytes(b)
			b = b[m:]
			s.Meta = decodeMeta(raw)
		default:
			m := protowire.ConsumeFieldValue(num, typ, b)
			b = b[m:]
		}
	}
	return s
}

func hashBytes(data []byte) int64 {
	var h int64 = 1469598103
	for _, b := range data {
		h = (h*131 + int64(b)) % 1000000007
	}
	return h
}

func spanChecksum(s *TelemetrySpan) int64 {
	var sampleSum int64
	for _, v := range s.Samples {
		sampleSum += v
	}
	var okV int64
	if s.Ok {
		okV = 1
	}
	scoreQ := int64(s.Score * 4.0)
	var psum int64
	if len(s.Payload) > 0 {
		psum = int64(s.Payload[0]) + int64(s.Payload[len(s.Payload)-1])
	}
	return (s.ID + int64(len(s.TraceID))*3 + int64(len(s.Service))*5 + int64(s.TimestampNs%100000) + s.Delta + okV*11 + scoreQ*13 + psum + sampleSum + int64(len(s.Meta.Key)) + int64(len(s.Meta.Value)) + s.Meta.Version*17) % 1000000007
}

func main() {
	mode := argText(1, "encode")
	rounds := argInt(2, 200000)
	spans := makeSpans()
	if mode == "decode" {
		encoded := make([][]byte, len(spans))
		for i := range spans {
			encoded[i] = encodeSpan(&spans[i])
		}
		var checksum int64
		for r := 0; r < rounds; r++ {
			s := decodeSpan(encoded[r%64])
			checksum = (checksum + spanChecksum(&s)) % 1000000007
		}
		fmt.Printf("protobuf_codec mode=%s rounds=%d\n", mode, rounds)
		fmt.Printf("checksum=%d\n", checksum)
		return
	}
	var totalBytes int64
	var firstHash int64
	for r := 0; r < rounds; r++ {
		raw := encodeSpan(&spans[r%64])
		totalBytes += int64(len(raw))
		if r == 0 {
			firstHash = hashBytes(raw)
		}
	}
	fmt.Printf("protobuf_codec mode=%s rounds=%d bytes=%d\n", mode, rounds, totalBytes)
	fmt.Printf("checksum=%d:%d\n", firstHash, totalBytes)
}
