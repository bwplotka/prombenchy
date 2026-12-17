package main

import (
	"bytes"
	"encoding/json"
	"math/rand/v2"
	"regexp"
	"strings"
	"testing"
	"time"
)

var criLineRE = regexp.MustCompile(`^(\S+) (stdout|stderr) ([FP]) (.*)$`)

func TestAppendRecordCRI_DefaultCorpus(t *testing.T) {
	now := time.Date(2026, 12, 8, 12, 0, 0, 123456789, time.UTC)
	ts := []byte(now.Format(time.RFC3339Nano))
	cfg := corpusConfig{
		multilineEvery: 50,
		longLineEvery:  200,
		longLineBytes:  20 * 1024,
	}

	rng := rand.New(rand.NewPCG(42, 1337))
	var buf, scratch []byte

	var sawGo, sawJava, sawPython, sawLong bool
	for seq := uint64(0); seq < 605; seq++ {
		var nLines uint64
		buf, nLines = appendRecordCRI(buf[:0], ts, scratch[:0], rng, seq, now, cfg)
		rawLines := strings.Split(strings.TrimSuffix(string(buf), "\n"), "\n")
		if uint64(len(rawLines)) != nLines {
			t.Fatalf("seq=%d: reported %d lines, got %d", seq, nLines, len(rawLines))
		}

		var partialPayload bytes.Buffer
		for i, line := range rawLines {
			m := criLineRE.FindStringSubmatch(line)
			if m == nil {
				t.Fatalf("seq=%d line %d invalid CRI format: %q", seq, i, line)
			}
			tag, payload := m[3], m[4]
			if cfg.longLineEvery > 0 && seq > 0 && seq%cfg.longLineEvery == 0 {
				if i < len(rawLines)-1 {
					if tag != "P" {
						t.Fatalf("seq=%d chunk %d expected P tag, got %s", seq, i, tag)
					}
					if len(payload) != criPartialSplitBytes {
						t.Fatalf("seq=%d chunk %d expected %d bytes, got %d", seq, i, criPartialSplitBytes, len(payload))
					}
				} else if tag != "F" {
					t.Fatalf("seq=%d final chunk expected F tag, got %s", seq, tag)
				}
				partialPayload.WriteString(payload)
			}
		}

		if cfg.longLineEvery > 0 && seq > 0 && seq%cfg.longLineEvery == 0 {
			sawLong = true
			if partialPayload.Len() <= criPartialSplitBytes {
				t.Fatalf("seq=%d expected reassembled payload > %d bytes, got %d", seq, criPartialSplitBytes, partialPayload.Len())
			}
			var decoded struct {
				Seq uint64 `json:"seq"`
			}
			if err := json.Unmarshal(partialPayload.Bytes(), &decoded); err != nil {
				t.Fatalf("seq=%d reassembled long line is not valid JSON: %v", seq, err)
			}
			if decoded.Seq != seq {
				t.Fatalf("seq=%d reassembled JSON seq=%d", seq, decoded.Seq)
			}
		} else if cfg.multilineEvery > 0 && seq > 0 && seq%cfg.multilineEvery == 0 {
			if nLines < 5 {
				t.Fatalf("seq=%d expected >=5 multiline stack lines, got %d", seq, nLines)
			}
			first := rawLines[0]
			switch {
			case strings.Contains(first, "panic:"):
				sawGo = true
			case strings.Contains(first, "java.lang.IllegalStateException:"):
				sawJava = true
			case strings.Contains(first, "Traceback (most recent call last):"):
				sawPython = true
			default:
				t.Fatalf("seq=%d unexpected multiline header: %q", seq, first)
			}
		}
	}

	if !sawGo || !sawJava || !sawPython || !sawLong {
		t.Fatalf("missing corpus types: go=%v java=%v python=%v long=%v", sawGo, sawJava, sawPython, sawLong)
	}
}

func TestAppendRecordCRI_DeterministicAndSingleLineMode(t *testing.T) {
	now := time.Date(2026, 12, 8, 12, 0, 0, 0, time.UTC)
	ts := []byte(now.Format(time.RFC3339Nano))

	run := func(cfg corpusConfig) []byte {
		rng := rand.New(rand.NewPCG(42, 1337))
		var out, buf, scratch []byte
		for seq := uint64(0); seq < 250; seq++ {
			var nLines uint64
			buf, nLines = appendRecordCRI(buf[:0], ts, scratch[:0], rng, seq, now, cfg)
			if cfg.multilineEvery == 0 && cfg.longLineEvery == 0 && nLines != 1 {
				t.Fatalf("single-line mode emitted %d lines for seq=%d", nLines, seq)
			}
			out = append(out, buf...)
		}
		return out
	}

	cfg := corpusConfig{multilineEvery: 50, longLineEvery: 200, longLineBytes: 20 * 1024}
	if !bytes.Equal(run(cfg), run(cfg)) {
		t.Fatal("default corpus output is not deterministic")
	}
	if len(run(corpusConfig{})) == 0 {
		t.Fatal("single-line mode emitted empty output")
	}
}
