package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func fullResourceLabels(ns, pod string) MonitoredResource {
	return MonitoredResource{
		Type: "k8s_container",
		Labels: map[string]string{
			"cluster_name":   "bwplotka-logbench",
			"namespace_name": ns,
			"pod_name":       pod,
			"container_name": "loggen",
		},
	}
}

func writeTempFile(tb testing.TB, name, content string) string {
	tb.Helper()
	p := filepath.Join(tb.TempDir(), name)
	if err := os.WriteFile(p, []byte(content), 0o600); err != nil {
		tb.Fatalf("write temp file %s: %v", name, err)
	}
	return p
}

func TestReadEntriesFormats(t *testing.T) {
	ndjson := strings.Join([]string{
		`{"severity":"INFO","jsonPayload":{"msg":"a","seq":1}}`,
		`{"severity":"WARNING","textPayload":"warn seq=2"}`,
	}, "\n") + "\n"

	jsonArray := `[
		{"severity":"INFO","jsonPayload":{"msg":"a","seq":1}},
		{"severity":"WARNING","textPayload":"warn seq=2"}
	]`

	wrapped := `{
		"entries": [
			{"severity":"INFO","jsonPayload":{"msg":"a","seq":1}},
			{"severity":"WARNING","textPayload":"warn seq=2"}
		],
		"nextPageToken": ""
	}`

	cases := []struct {
		name  string
		input string
		want  int
	}{
		{name: "ndjson", input: ndjson, want: 2},
		{name: "json_array", input: jsonArray, want: 2},
		{name: "entries_wrapper", input: wrapped, want: 2},
		{name: "empty_wrapper", input: `{"entries":[]}`, want: 0},
		{name: "empty_input", input: "   \n\t\n", want: 0},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := ReadEntries(strings.NewReader(tc.input))
			if err != nil {
				t.Fatalf("ReadEntries failed: %v", err)
			}
			if len(got) != tc.want {
				t.Fatalf("got %d entries, want %d", len(got), tc.want)
			}
		})
	}
}

func TestExtractSeq(t *testing.T) {
	cases := []struct {
		name    string
		entry   LogEntry
		wantSeq uint64
		wantOK  bool
	}{
		{
			name:    "json_number",
			entry:   LogEntry{JSONPayload: map[string]any{"seq": json.Number("42")}},
			wantSeq: 42,
			wantOK:  true,
		},
		{
			name:    "json_string",
			entry:   LogEntry{JSONPayload: map[string]any{"seq": "9001"}},
			wantSeq: 9001,
			wantOK:  true,
		},
		{
			name:    "text_json_regex",
			entry:   LogEntry{TextPayload: `{"level":"INFO","msg":"ok","seq":108}`},
			wantSeq: 108,
			wantOK:  true,
		},
		{
			name:    "text_kv_regex",
			entry:   LogEntry{TextPayload: `I0410 12:00:00.000000 1 controller.go:42] Reconciled pod seq=77`},
			wantSeq: 77,
			wantOK:  true,
		},
		{
			name:    "json_message_fallback",
			entry:   LogEntry{JSONPayload: map[string]any{"message": "completed batch seq=33"}},
			wantSeq: 33,
			wantOK:  true,
		},
		{
			name:    "json_log_fallback",
			entry:   LogEntry{JSONPayload: map[string]any{"log": `{"msg":"wrapped","seq": 55}`}},
			wantSeq: 55,
			wantOK:  true,
		},
		{
			name:   "no_seq",
			entry:  LogEntry{TextPayload: "goroutine 1 [running]:"},
			wantOK: false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			seq, ok := ExtractSeq(tc.entry)
			if ok != tc.wantOK || seq != tc.wantSeq {
				t.Fatalf("ExtractSeq() = (%d, %v), want (%d, %v)", seq, ok, tc.wantSeq, tc.wantOK)
			}
		})
	}
}

func TestAnalyzeEntriesContiguous(t *testing.T) {
	entries := []LogEntry{
		{
			Severity:       "INFO",
			JSONPayload:    map[string]any{"msg": "http", "seq": json.Number("0")},
			Resource:       fullResourceLabels("fluentbit", "loggen-0"),
			Labels:         map[string]string{"k8s-pod/app": "loggen"},
			SourceLocation: &SourceLocation{File: "controller.go", Line: "42"},
		},
		{
			Severity:    "WARNING",
			TextPayload: "W0410 12:00:01.000000 1 reflector.go:10] watch ended seq=1",
			Resource:    fullResourceLabels("fluentbit", "loggen-0"),
			Labels:      map[string]string{"k8s-pod/app": "loggen"},
		},
		{
			Severity:    "ERROR",
			JSONPayload: map[string]any{"msg": "db err", "seq": "2"},
			Resource:    fullResourceLabels("fluentbit", "loggen-0"),
		},
		{
			Severity:    "",
			TextPayload: "plain message seq=3",
			Resource:    fullResourceLabels("fluentbit", "loggen-0"),
		},
	}

	rep, err := AnalyzeEntries(entries, AnalyzeOptions{})
	if err != nil {
		t.Fatalf("AnalyzeEntries failed: %v", err)
	}

	if rep.TotalEntries != 4 || rep.WithSeq != 4 || rep.WithoutSeq != 0 || rep.UniqueSeq != 4 {
		t.Fatalf("unexpected counts: %+v", rep)
	}
	if rep.MissingSeq != 0 || rep.MissingRanges != "" || rep.LossPct != 0 {
		t.Fatalf("expected 0 loss, got missing=%d ranges=%q loss=%.2f", rep.MissingSeq, rep.MissingRanges, rep.LossPct)
	}
	if rep.DuplicateEntries != 0 || rep.DuplicateSeqIDs != 0 || rep.DuplicatePct != 0 {
		t.Fatalf("expected 0 duplicates, got %+v", rep)
	}
	if rep.SeverityCounts["INFO"] != 1 || rep.SeverityCounts["WARNING"] != 1 || rep.SeverityCounts["ERROR"] != 1 || rep.SeverityCounts["DEFAULT"] != 1 {
		t.Fatalf("unexpected severity breakdown: %+v", rep.SeverityCounts)
	}
	if rep.AllResourceLabelsCount != 4 || rep.MissingResourceLabelsCount != 0 {
		t.Fatalf("unexpected resource label counts: all=%d missing=%d", rep.AllResourceLabelsCount, rep.MissingResourceLabelsCount)
	}
	if rep.K8sPodLabelsCount != 2 {
		t.Fatalf("got k8s_pod_labels_count=%d, want 2", rep.K8sPodLabelsCount)
	}
	if rep.JSONPayloadCount != 2 || rep.TextPayloadCount != 2 || rep.SourceLocationCount != 1 {
		t.Fatalf("unexpected payload/source counts: json=%d text=%d src=%d", rep.JSONPayloadCount, rep.TextPayloadCount, rep.SourceLocationCount)
	}
	if rep.OrphanedStackFrames != 0 || rep.RawCRIPrefixCount != 0 {
		t.Fatalf("unexpected anomalies: orphans=%d raw_cri=%d", rep.OrphanedStackFrames, rep.RawCRIPrefixCount)
	}

	failures := EvaluateGates(VerifyOutput{Report: rep}, GateOptions{
		FailOnLoss:       true,
		FailOnDuplicates: true,
		FailOnOrphans:    true,
		FailOnRawCRI:     true,
	})
	if len(failures) != 0 {
		t.Fatalf("expected all gates to pass, got %v", failures)
	}
}

func TestAnalyzeEntriesMissingAndDuplicates(t *testing.T) {
	// Observed seqs: 8, 9, 9, 13, 13, 13, 14 (with expected range 8..16 -> missing 10-12, 15-16).
	seqs := []uint64{8, 9, 9, 13, 13, 13, 14}
	entries := make([]LogEntry, 0, len(seqs))
	for _, s := range seqs {
		entries = append(entries, LogEntry{
			Severity:    "INFO",
			TextPayload: fmt.Sprintf("event seq=%d", s),
			Resource:    fullResourceLabels("otap-rust", "loggen-0"),
		})
	}

	expMin, expMax := uint64(8), uint64(16)
	rep, err := AnalyzeEntries(entries, AnalyzeOptions{
		ExpectedMin: &expMin,
		ExpectedMax: &expMax,
	})
	if err != nil {
		t.Fatalf("AnalyzeEntries failed: %v", err)
	}

	if rep.ExpectedCount != 9 {
		t.Fatalf("expected_count=%d, want 9", rep.ExpectedCount)
	}
	if rep.UniqueSeq != 4 {
		t.Fatalf("unique_seq=%d, want 4", rep.UniqueSeq)
	}
	if rep.MissingSeq != 5 {
		t.Fatalf("missing_seq=%d, want 5", rep.MissingSeq)
	}
	if rep.MissingRanges != "10-12, 15-16" {
		t.Fatalf("missing_ranges=%q, want %q", rep.MissingRanges, "10-12, 15-16")
	}
	if rep.DuplicateSeqIDs != 2 || rep.DuplicateEntries != 3 {
		t.Fatalf("duplicates: ids=%d entries=%d, want ids=2 entries=3", rep.DuplicateSeqIDs, rep.DuplicateEntries)
	}
	if len(rep.DuplicateSamples) != 2 || rep.DuplicateSamples[0] != (DuplicateSample{Seq: 9, Count: 2}) || rep.DuplicateSamples[1] != (DuplicateSample{Seq: 13, Count: 3}) {
		t.Fatalf("unexpected duplicate samples: %+v", rep.DuplicateSamples)
	}

	failures := EvaluateGates(VerifyOutput{Report: rep}, GateOptions{
		FailOnLoss:       true,
		FailOnDuplicates: true,
	})
	if len(failures) != 2 {
		t.Fatalf("expected 2 gate failures, got %v", failures)
	}
}

func TestAnalyzeEntriesOrphansRawCRIAndLargePayload(t *testing.T) {
	largeBody := strings.Repeat("x", 18*1024) + " seq=2"
	entries := []LogEntry{
		{
			// Properly joined multiline entry carries seq and must not be flagged as an orphan.
			Severity:    "ERROR",
			TextPayload: "E0410 12:00:00.000000 1 main.go:10] panic: boom seq=1\ngoroutine 1 [running]:\n\tmain.go:10",
			Resource:    fullResourceLabels("otap", "loggen-0"),
		},
		{
			Severity:    "INFO",
			TextPayload: largeBody,
			Resource:    fullResourceLabels("otap", "loggen-0"),
		},
		{
			// Split Go goroutine header.
			Severity:    "DEFAULT",
			TextPayload: "goroutine 42 [running]:",
		},
		{
			// Split Java stack frame.
			Severity:    "DEFAULT",
			TextPayload: "\tat com.example.Service.handle(Service.java:88)",
		},
		{
			// Split Python traceback frame.
			Severity:    "DEFAULT",
			TextPayload: `  File "/app/server.py", line 104, in dispatch`,
		},
		{
			// Split Go created-by line.
			Severity:    "DEFAULT",
			TextPayload: "created by net/http.(*Server).Serve in goroutine 1",
		},
		{
			// Split Java Caused by line.
			Severity:    "DEFAULT",
			TextPayload: "Caused by: java.io.IOException: connection reset",
		},
		{
			// Split panic line without seq.
			Severity:    "DEFAULT",
			TextPayload: "panic: runtime error: invalid memory address",
		},
		{
			// Unstripped CRI partial/full prefix.
			Severity:    "INFO",
			TextPayload: "2026-04-10T12:00:02.123456789Z stdout F {\"msg\":\"raw cri\",\"seq\":3}",
			Resource:    fullResourceLabels("otap", "loggen-0"),
		},
	}

	rep, err := AnalyzeEntries(entries, AnalyzeOptions{})
	if err != nil {
		t.Fatalf("AnalyzeEntries failed: %v", err)
	}

	if rep.OrphanedStackFrames != 6 {
		t.Fatalf("orphaned_stack_frames=%d, want 6 (samples=%v)", rep.OrphanedStackFrames, rep.OrphanSamples)
	}
	if len(rep.OrphanSamples) != maxIssueSamples {
		t.Fatalf("expected orphan samples capped at %d, got %d", maxIssueSamples, len(rep.OrphanSamples))
	}
	if rep.RawCRIPrefixCount != 1 {
		t.Fatalf("raw_cri_prefix_count=%d, want 1", rep.RawCRIPrefixCount)
	}
	if rep.MaxPayloadBytes != len(largeBody) {
		t.Fatalf("max_payload_bytes=%d, want %d", rep.MaxPayloadBytes, len(largeBody))
	}
	if rep.PayloadsOver16KiB != 1 {
		t.Fatalf("payloads_over_16kib=%d, want 1", rep.PayloadsOver16KiB)
	}

	failures := EvaluateGates(VerifyOutput{Report: rep}, GateOptions{
		FailOnOrphans: true,
		FailOnRawCRI:  true,
	})
	if len(failures) != 2 {
		t.Fatalf("expected 2 gate failures (orphans + raw CRI), got %v", failures)
	}
}

func TestCompareEntriesParity(t *testing.T) {
	baseline := []LogEntry{
		{
			// fluentbit-gke-prod unpacks JSON into jsonPayload and extracts severity.
			Severity:    "INFO",
			JSONPayload: map[string]any{"level": "INFO", "msg": "handled HTTP request", "seq": json.Number("1")},
			Resource:    fullResourceLabels("fluentbit-gke-prod", "loggen-0"),
		},
		{
			// fluentbit-gke-prod extracts glog sourceLocation and WARNING severity.
			Severity:       "WARNING",
			TextPayload:    "watch of *v1.Pod ended seq=2",
			Resource:       fullResourceLabels("fluentbit-gke-prod", "loggen-0"),
			SourceLocation: &SourceLocation{File: "reflector.go", Line: "242"},
		},
		{
			// Identical entry across both pipelines.
			Severity:    "ERROR",
			TextPayload: "failed to commit seq=3",
			Resource:    fullResourceLabels("fluentbit-gke-prod", "loggen-0"),
		},
		{
			// Only present in baseline.
			Severity:    "INFO",
			TextPayload: "only baseline seq=4",
			Resource:    fullResourceLabels("fluentbit-gke-prod", "loggen-0"),
		},
	}

	candidate := []LogEntry{
		{
			// otap-rust-gke-prod leaves raw JSON in textPayload and drops one key.
			Severity:    "INFO",
			TextPayload: `{"level":"INFO","msg":"handled HTTP request","seq":1}`,
			Resource:    fullResourceLabels("otap-rust-gke-prod", "loggen-0"),
		},
		{
			// otap-rust-gke-prod misses sourceLocation, has different severity, and omits pod_name.
			Severity:    "INFO",
			TextPayload: "watch of *v1.Pod ended (truncated) seq=2",
			Resource: MonitoredResource{
				Type: "k8s_container",
				Labels: map[string]string{
					"cluster_name":   "bwplotka-logbench",
					"namespace_name": "otap-rust-gke-prod",
					"container_name": "loggen",
				},
			},
		},
		{
			// Identical entry (ignoring namespace_name).
			Severity:    "ERROR",
			TextPayload: "failed to commit seq=3",
			Resource:    fullResourceLabels("otap-rust-gke-prod", "loggen-0"),
		},
		{
			// Only present in candidate.
			Severity:    "INFO",
			TextPayload: "only candidate seq=5",
			Resource:    fullResourceLabels("otap-rust-gke-prod", "loggen-0"),
		},
	}

	parity := CompareEntries(baseline, candidate, CompareOptions{
		IgnoreResourceLabels: []string{"namespace_name"},
	})

	if parity.BaselineUniqueSeq != 4 || parity.CandidateUniqueSeq != 4 || parity.SharedSeq != 3 {
		t.Fatalf("unexpected coverage: %+v", parity)
	}
	if parity.OnlyInBaseline != 1 || parity.OnlyInCandidate != 1 {
		t.Fatalf("unexpected non-overlap counts: %+v", parity)
	}
	if parity.PayloadKindMismatches != 1 {
		t.Fatalf("payload_kind_mismatches=%d, want 1", parity.PayloadKindMismatches)
	}
	if parity.SeverityMismatches != 1 {
		t.Fatalf("severity_mismatches=%d, want 1", parity.SeverityMismatches)
	}
	if parity.SourceLocationMismatches != 1 {
		t.Fatalf("source_location_mismatches=%d, want 1", parity.SourceLocationMismatches)
	}
	if parity.ResourceLabelsMismatches != 1 {
		t.Fatalf("resource_labels_mismatches=%d, want 1", parity.ResourceLabelsMismatches)
	}
	if parity.PayloadBodyMismatches != 1 {
		t.Fatalf("payload_body_mismatches=%d, want 1", parity.PayloadBodyMismatches)
	}
	if len(parity.DiffSamples) != 2 {
		t.Fatalf("diff_samples=%d, want 2 (%+v)", len(parity.DiffSamples), parity.DiffSamples)
	}
	if parity.DiffSamples[0].Seq != 1 || parity.DiffSamples[1].Seq != 2 {
		t.Fatalf("unexpected diff sample ordering: %+v", parity.DiffSamples)
	}

	failures := EvaluateGates(VerifyOutput{Parity: &parity}, GateOptions{FailOnParityDiff: true})
	if len(failures) != 1 {
		t.Fatalf("expected 1 parity gate failure, got %v", failures)
	}
}

func TestListEntriesPagination(t *testing.T) {
	var seenTokens []string
	var seenFilter string
	var seenAuth string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != "/v2/entries:list" {
			http.Error(w, "unexpected request", http.StatusBadRequest)
			return
		}
		seenAuth = r.Header.Get("Authorization")
		var req listEntriesRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		seenTokens = append(seenTokens, req.PageToken)
		seenFilter = req.Filter

		w.Header().Set("Content-Type", "application/json")
		switch req.PageToken {
		case "":
			_ = json.NewEncoder(w).Encode(listEntriesResponse{
				Entries: []LogEntry{
					{Severity: "INFO", JSONPayload: map[string]any{"seq": 10}, Resource: fullResourceLabels("otap", "loggen-0")},
					{Severity: "INFO", JSONPayload: map[string]any{"seq": 11}, Resource: fullResourceLabels("otap", "loggen-0")},
				},
				NextPageToken: "page-2",
			})
		case "page-2":
			_ = json.NewEncoder(w).Encode(listEntriesResponse{
				Entries: []LogEntry{
					{Severity: "WARNING", TextPayload: "warn seq=12", Resource: fullResourceLabels("otap", "loggen-0"), SourceLocation: &SourceLocation{File: "app.go", Line: "99"}},
				},
				NextPageToken: "",
			})
		default:
			http.Error(w, "unknown page token", http.StatusBadRequest)
		}
	}))
	defer srv.Close()

	entries, err := ListEntries(t.Context(), ListOptions{
		APIBaseURL:  srv.URL,
		Project:     "test-proj",
		Cluster:     "bwplotka-logbench",
		Namespace:   "otap",
		Pod:         "loggen-0",
		Start:       "2026-04-10T00:00:00Z",
		End:         "2026-04-10T00:05:00Z",
		Filter:      `severity>="INFO"`,
		AccessToken: "secret-token",
		PageSize:    2,
		HTTPClient:  srv.Client(),
	})
	if err != nil {
		t.Fatalf("ListEntries failed: %v", err)
	}
	if len(entries) != 3 {
		t.Fatalf("got %d entries, want 3", len(entries))
	}
	if seenAuth != "Bearer secret-token" {
		t.Fatalf("auth header = %q, want %q", seenAuth, "Bearer secret-token")
	}
	if len(seenTokens) != 2 || seenTokens[0] != "" || seenTokens[1] != "page-2" {
		t.Fatalf("unexpected pagination tokens: %v", seenTokens)
	}
	for _, wantClause := range []string{
		`resource.labels.cluster_name="bwplotka-logbench"`,
		`resource.labels.namespace_name="otap"`,
		`resource.labels.pod_name="loggen-0"`,
		`timestamp>="2026-04-10T00:00:00Z"`,
		`timestamp<="2026-04-10T00:05:00Z"`,
		`(severity>="INFO")`,
	} {
		if !strings.Contains(seenFilter, wantClause) {
			t.Fatalf("filter %q missing %q", seenFilter, wantClause)
		}
	}
}

func TestRunCLIFileAndCompare(t *testing.T) {
	basePath := writeTempFile(t, "base.ndjson", strings.Join([]string{
		`{"severity":"INFO","jsonPayload":{"msg":"ok","seq":1},"resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"ns","pod_name":"p","container_name":"loggen"}}}`,
		`{"severity":"ERROR","textPayload":"boom seq=2","resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"ns","pod_name":"p","container_name":"loggen"}}}`,
	}, "\n"))
	candPath := writeTempFile(t, "cand.json", `[
		{"severity":"INFO","textPayload":"{\"msg\":\"ok\",\"seq\":1}","resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"ns","pod_name":"p","container_name":"loggen"}}},
		{"severity":"ERROR","textPayload":"boom seq=2","resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"ns","pod_name":"p","container_name":"loggen"}}}
	]`)

	var stdout, stderr bytes.Buffer
	err := run(t.Context(), []string{
		"--input-file", basePath,
		"--compare-file", candPath,
		"--format", "json",
		"--fail-on-loss",
		"--fail-on-duplicates",
	}, &stdout, &stderr)
	if err != nil {
		t.Fatalf("run() failed unexpectedly: %v (stderr=%s)", err, stderr.String())
	}

	var out VerifyOutput
	if err := json.Unmarshal(stdout.Bytes(), &out); err != nil {
		t.Fatalf("unmarshal CLI json output: %v\n%s", err, stdout.String())
	}
	if out.Parity == nil || out.Parity.PayloadKindMismatches != 1 || out.Parity.PayloadBodyMismatches != 0 {
		t.Fatalf("unexpected parity output: %+v", out.Parity)
	}

	stdout.Reset()
	stderr.Reset()
	err = run(t.Context(), []string{
		"--input-file", basePath,
		"--compare-file", candPath,
		"--format", "text",
		"--fail-on-parity-diff",
	}, &stdout, &stderr)
	if err == nil || !strings.Contains(err.Error(), "parity diff") {
		t.Fatalf("expected parity gate error, got %v", err)
	}
	if !strings.Contains(stdout.String(), "=== Parity Comparison ===") {
		t.Fatalf("expected text parity report in stdout, got:\n%s", stdout.String())
	}
}

func TestRunCLICompareNamespace(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req listEntriesRequest
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		switch {
		case strings.Contains(req.Filter, `namespace_name="fluentbit-gke-prod"`):
			// Include numeric sourceLocation.line to verify flexible JSON unmarshaling.
			_, _ = w.Write([]byte(`{"entries":[{"severity":"INFO","textPayload":"ok seq=1","resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"fluentbit-gke-prod","pod_name":"loggen-0","container_name":"loggen"}},"sourceLocation":{"file":"a.go","line":12}}]}`))
		case strings.Contains(req.Filter, `namespace_name="otap-rust-gke-prod"`):
			_, _ = w.Write([]byte(`{"entries":[{"severity":"INFO","textPayload":"ok seq=1","resource":{"type":"k8s_container","labels":{"cluster_name":"c","namespace_name":"otap-rust-gke-prod","pod_name":"loggen-0","container_name":"loggen"}},"sourceLocation":{"file":"a.go","line":"12"}}]}`))
		default:
			http.Error(w, "unexpected filter: "+req.Filter, http.StatusBadRequest)
		}
	}))
	defer srv.Close()

	var stdout, stderr bytes.Buffer
	err := run(t.Context(), []string{
		"--api-base-url", srv.URL,
		"--access-token", "tok",
		"--project", "p",
		"--cluster", "c",
		"--namespace", "fluentbit-gke-prod",
		"--compare-namespace", "otap-rust-gke-prod",
		"--format", "json",
		"--fail-on-loss",
		"--fail-on-duplicates",
		"--fail-on-orphans",
		"--fail-on-raw-cri",
		"--fail-on-parity-diff",
	}, &stdout, &stderr)
	if err != nil {
		t.Fatalf("run() failed unexpectedly: %v (stderr=%s)", err, stderr.String())
	}

	var out VerifyOutput
	if err := json.Unmarshal(stdout.Bytes(), &out); err != nil {
		t.Fatalf("unmarshal output: %v", err)
	}
	if out.Parity == nil || out.Parity.SharedSeq != 1 || out.Parity.HasDiffs() {
		t.Fatalf("expected clean cross-namespace parity, got %+v", out.Parity)
	}
}
