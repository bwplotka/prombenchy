package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math"
	"net/http"
	"os"
	"os/exec"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
)

const (
	defaultAPIBaseURL    = "https://logging.googleapis.com"
	defaultPageSize      = 1000
	criChunkBoundary     = 16 * 1024
	maxMissingRangesShow = 20
	maxDuplicateSamples  = 10
	maxIssueSamples      = 5
	maxParityDiffSamples = 5
	maxSamplePreviewLen  = 120
)

var (
	requiredResourceLabels = []string{"cluster_name", "namespace_name", "pod_name", "container_name"}

	seqJSONPattern = regexp.MustCompile(`"seq"\s*:\s*"?(\d+)"?`)
	seqKVPattern   = regexp.MustCompile(`\bseq=(\d+)\b`)
	rawCRIPattern  = regexp.MustCompile(`^\d{4}-\d{2}-\d{2}T\S+\s+(stdout|stderr)\s+[FP]\s+`)
	orphanPattern  = regexp.MustCompile(`^(?:goroutine\s|[ \t]+at\s+|[ \t]+File "|created by\s+|panic:\s|fatal error:\s|Caused by:|Traceback \(most recent call last\):|\t\S+\.go:\d+|\t\.\.\. \d+ more)`)
)

// LogEntry models the Cloud Logging v2 LogEntry JSON fields inspected by the verifier.
type LogEntry struct {
	LogName        string            `json:"logName,omitempty"`
	Timestamp      string            `json:"timestamp,omitempty"`
	InsertID       string            `json:"insertId,omitempty"`
	Severity       string            `json:"severity,omitempty"`
	TextPayload    string            `json:"textPayload,omitempty"`
	JSONPayload    map[string]any    `json:"jsonPayload,omitempty"`
	Resource       MonitoredResource `json:"resource,omitempty"`
	Labels         map[string]string `json:"labels,omitempty"`
	SourceLocation *SourceLocation   `json:"sourceLocation,omitempty"`
}

// MonitoredResource models Cloud Logging entry.resource.
type MonitoredResource struct {
	Type   string            `json:"type,omitempty"`
	Labels map[string]string `json:"labels,omitempty"`
}

// SourceLocation models Cloud Logging entry.sourceLocation.
type SourceLocation struct {
	File     string `json:"file,omitempty"`
	Line     string `json:"line,omitempty"`
	Function string `json:"function,omitempty"`
}

// UnmarshalJSON accepts line numbers encoded as either JSON strings (Cloud Logging REST) or integers.
func (s *SourceLocation) UnmarshalJSON(data []byte) error {
	var raw struct {
		File     string          `json:"file"`
		Line     json.RawMessage `json:"line"`
		Function string          `json:"function"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	s.File = raw.File
	s.Function = raw.Function
	if trimmed := bytes.TrimSpace(raw.Line); len(trimmed) > 0 && !bytes.Equal(trimmed, []byte("null")) {
		var str string
		if err := json.Unmarshal(trimmed, &str); err == nil {
			s.Line = str
		} else {
			s.Line = string(trimmed)
		}
	}
	return nil
}

// DuplicateSample records a duplicated sequence number and its total observation count.
type DuplicateSample struct {
	Seq   uint64 `json:"seq"`
	Count int    `json:"count"`
}

// AnalyzeOptions configures optional sequence range overrides for AnalyzeEntries.
type AnalyzeOptions struct {
	ExpectedMin *uint64
	ExpectedMax *uint64
}

// Report summarizes sequence accounting and payload correctness for a single log stream.
type Report struct {
	TotalEntries               int               `json:"total_entries"`
	WithSeq                    int               `json:"with_seq"`
	WithoutSeq                 int               `json:"without_seq"`
	UniqueSeq                  int               `json:"unique_seq"`
	ObservedMinSeq             *uint64           `json:"observed_min_seq,omitempty"`
	ObservedMaxSeq             *uint64           `json:"observed_max_seq,omitempty"`
	ExpectedMinSeq             *uint64           `json:"expected_min_seq,omitempty"`
	ExpectedMaxSeq             *uint64           `json:"expected_max_seq,omitempty"`
	ExpectedCount              uint64            `json:"expected_count"`
	MissingSeq                 uint64            `json:"missing_seq"`
	MissingRanges              string            `json:"missing_ranges,omitempty"`
	DuplicateEntries           int               `json:"duplicate_entries"`
	DuplicateSeqIDs            int               `json:"duplicate_seq_ids"`
	DuplicateSamples           []DuplicateSample `json:"duplicate_samples,omitempty"`
	LossPct                    float64           `json:"loss_pct"`
	DuplicatePct               float64           `json:"duplicate_pct"`
	SeverityCounts             map[string]int    `json:"severity_counts"`
	ResourceLabelCounts        map[string]int    `json:"resource_label_counts"`
	AllResourceLabelsCount     int               `json:"all_resource_labels_count"`
	MissingResourceLabelsCount int               `json:"missing_resource_labels_count"`
	K8sPodLabelsCount          int               `json:"k8s_pod_labels_count"`
	JSONPayloadCount           int               `json:"json_payload_count"`
	TextPayloadCount           int               `json:"text_payload_count"`
	EmptyPayloadCount          int               `json:"empty_payload_count"`
	SourceLocationCount        int               `json:"source_location_count"`
	OrphanedStackFrames        int               `json:"orphaned_stack_frames"`
	OrphanSamples              []string          `json:"orphan_samples,omitempty"`
	RawCRIPrefixCount          int               `json:"raw_cri_prefix_count"`
	RawCRISamples              []string          `json:"raw_cri_samples,omitempty"`
	MaxPayloadBytes            int               `json:"max_payload_bytes"`
	PayloadsOver16KiB          int               `json:"payloads_over_16kib"`
}

// CompareOptions configures field-by-field parity comparison.
type CompareOptions struct {
	IgnoreResourceLabels []string
}

// ParityDiffSample shows a concrete field-level difference for a shared seq ID.
type ParityDiffSample struct {
	Seq    uint64   `json:"seq"`
	Fields []string `json:"fields"`
	Detail string   `json:"detail"`
}

// ParityReport summarizes field-by-field differences between baseline and candidate entries.
type ParityReport struct {
	BaselineUniqueSeq        int                `json:"baseline_unique_seq"`
	CandidateUniqueSeq       int                `json:"candidate_unique_seq"`
	SharedSeq                int                `json:"shared_seq"`
	OnlyInBaseline           int                `json:"only_in_baseline"`
	OnlyInCandidate          int                `json:"only_in_candidate"`
	SeverityMismatches       int                `json:"severity_mismatches"`
	PayloadKindMismatches    int                `json:"payload_kind_mismatches"`
	SourceLocationMismatches int                `json:"source_location_mismatches"`
	ResourceLabelsMismatches int                `json:"resource_labels_mismatches"`
	PayloadBodyMismatches    int                `json:"payload_body_mismatches"`
	DiffSamples              []ParityDiffSample `json:"diff_samples,omitempty"`
}

// HasDiffs reports whether the parity comparison detected any mismatches or failed to overlap.
func (p ParityReport) HasDiffs() bool {
	if p.SeverityMismatches > 0 || p.PayloadKindMismatches > 0 ||
		p.SourceLocationMismatches > 0 || p.ResourceLabelsMismatches > 0 ||
		p.PayloadBodyMismatches > 0 {
		return true
	}
	return p.SharedSeq == 0 && (p.BaselineUniqueSeq > 0 || p.CandidateUniqueSeq > 0)
}

// VerifyOutput is the top-level report rendered in text or JSON format.
type VerifyOutput struct {
	Report    Report        `json:"report"`
	Candidate *Report       `json:"candidate,omitempty"`
	Parity    *ParityReport `json:"parity,omitempty"`
}

// GateOptions defines exit-code failure gates for CI and automated verification.
type GateOptions struct {
	FailOnLoss       bool
	FailOnDuplicates bool
	FailOnOrphans    bool
	FailOnRawCRI     bool
	FailOnParityDiff bool
}

// ListOptions configures live Cloud Logging v2 entries:list queries.
type ListOptions struct {
	APIBaseURL  string
	Project     string
	Cluster     string
	Namespace   string
	Pod         string
	Start       string
	End         string
	Filter      string
	AccessToken string
	PageSize    int
	MaxEntries  int
	HTTPClient  *http.Client
}

type listEntriesRequest struct {
	ResourceNames []string `json:"resourceNames"`
	Filter        string   `json:"filter,omitempty"`
	OrderBy       string   `json:"orderBy,omitempty"`
	PageSize      int      `json:"pageSize,omitempty"`
	PageToken     string   `json:"pageToken,omitempty"`
}

type listEntriesResponse struct {
	Entries       []LogEntry `json:"entries"`
	NextPageToken string     `json:"nextPageToken"`
}

// LoadEntriesFromFile parses exported Cloud Logging entries from NDJSON, a JSON array, or {"entries":[...]}.
func LoadEntriesFromFile(path string) ([]LogEntry, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, fmt.Errorf("open input file %q: %w", path, err)
	}
	defer f.Close()
	return ReadEntries(f)
}

// ReadEntries parses Cloud Logging entries from NDJSON, a JSON array, or {"entries":[...]} streams.
func ReadEntries(r io.Reader) ([]LogEntry, error) {
	br := bufio.NewReader(r)
	for {
		b, err := br.ReadByte()
		if errors.Is(err, io.EOF) {
			return nil, nil
		}
		if err != nil {
			return nil, fmt.Errorf("read input: %w", err)
		}
		if b != ' ' && b != '\t' && b != '\r' && b != '\n' {
			if err := br.UnreadByte(); err != nil {
				return nil, fmt.Errorf("unread input byte: %w", err)
			}
			break
		}
	}

	first, err := br.Peek(1)
	if err != nil {
		return nil, fmt.Errorf("peek input: %w", err)
	}

	dec := json.NewDecoder(br)
	dec.UseNumber()

	if first[0] == '[' {
		var entries []LogEntry
		if err := dec.Decode(&entries); err != nil {
			return nil, fmt.Errorf("decode entries array: %w", err)
		}
		return entries, nil
	}

	var entries []LogEntry
	for {
		var raw json.RawMessage
		if err := dec.Decode(&raw); errors.Is(err, io.EOF) {
			break
		} else if err != nil {
			return nil, fmt.Errorf("decode entry stream: %w", err)
		}

		// Detect {"entries":[...]} API response wrappers before falling back to single LogEntry decoding.
		var wrapper struct {
			Entries json.RawMessage `json:"entries"`
		}
		if err := json.Unmarshal(raw, &wrapper); err != nil {
			return nil, fmt.Errorf("inspect json object: %w", err)
		}
		if len(wrapper.Entries) > 0 {
			if trimmed := bytes.TrimSpace(wrapper.Entries); !bytes.Equal(trimmed, []byte("null")) {
				var batch []LogEntry
				if err := decodeJSON(bytes.NewReader(trimmed), &batch); err != nil {
					return nil, fmt.Errorf("decode wrapped entries: %w", err)
				}
				entries = append(entries, batch...)
			}
			continue
		}

		var entry LogEntry
		if err := decodeJSON(bytes.NewReader(raw), &entry); err != nil {
			return nil, fmt.Errorf("decode log entry: %w", err)
		}
		entries = append(entries, entry)
	}
	return entries, nil
}

// BuildFilter builds a Cloud Logging filter expression from structured flags and optional raw filter text.
func BuildFilter(opts ListOptions) string {
	var clauses []string
	if opts.Cluster != "" {
		clauses = append(clauses, fmt.Sprintf("resource.labels.cluster_name=%q", opts.Cluster))
	}
	if opts.Namespace != "" {
		clauses = append(clauses, fmt.Sprintf("resource.labels.namespace_name=%q", opts.Namespace))
	}
	if opts.Pod != "" {
		clauses = append(clauses, fmt.Sprintf("resource.labels.pod_name=%q", opts.Pod))
	}
	if opts.Start != "" {
		clauses = append(clauses, fmt.Sprintf("timestamp>=%q", opts.Start))
	}
	if opts.End != "" {
		clauses = append(clauses, fmt.Sprintf("timestamp<=%q", opts.End))
	}
	if extra := strings.TrimSpace(opts.Filter); extra != "" {
		if len(clauses) > 0 {
			clauses = append(clauses, "("+extra+")")
		} else {
			clauses = append(clauses, extra)
		}
	}
	return strings.Join(clauses, " AND ")
}

// ListEntries fetches Cloud Logging entries using POST /v2/entries:list with full nextPageToken pagination.
func ListEntries(ctx context.Context, opts ListOptions) ([]LogEntry, error) {
	if opts.Project == "" {
		return nil, errors.New("project is required for live Cloud Logging queries (set --project or PROJECT_ID)")
	}
	baseURL := strings.TrimRight(opts.APIBaseURL, "/")
	if baseURL == "" {
		baseURL = defaultAPIBaseURL
	}
	pageSize := opts.PageSize
	if pageSize <= 0 {
		pageSize = defaultPageSize
	}
	client := opts.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 60 * time.Second}
	}

	token, err := resolveAccessToken(ctx, opts.AccessToken)
	if err != nil {
		return nil, err
	}

	endpoint := baseURL + "/v2/entries:list"
	filter := BuildFilter(opts)
	var entries []LogEntry
	var pageToken string

	for {
		reqPageSize := pageSize
		if opts.MaxEntries > 0 {
			remaining := opts.MaxEntries - len(entries)
			if remaining <= 0 {
				break
			}
			if remaining < reqPageSize {
				reqPageSize = remaining
			}
		}

		body, err := json.Marshal(listEntriesRequest{
			ResourceNames: []string{"projects/" + opts.Project},
			Filter:        filter,
			OrderBy:       "timestamp asc",
			PageSize:      reqPageSize,
			PageToken:     pageToken,
		})
		if err != nil {
			return nil, fmt.Errorf("marshal entries:list request: %w", err)
		}

		req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(body))
		if err != nil {
			return nil, fmt.Errorf("build entries:list request: %w", err)
		}
		req.Header.Set("Content-Type", "application/json")
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}

		resp, err := client.Do(req)
		if err != nil {
			return nil, fmt.Errorf("call entries:list: %w", err)
		}

		if resp.StatusCode != http.StatusOK {
			errBody, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
			resp.Body.Close()
			return nil, fmt.Errorf("entries:list returned HTTP %d: %s", resp.StatusCode, strings.TrimSpace(string(errBody)))
		}

		var page listEntriesResponse
		decodeErr := decodeJSON(resp.Body, &page)
		resp.Body.Close()
		if decodeErr != nil {
			return nil, fmt.Errorf("decode entries:list response: %w", decodeErr)
		}

		entries = append(entries, page.Entries...)
		if opts.MaxEntries > 0 && len(entries) >= opts.MaxEntries {
			entries = entries[:opts.MaxEntries]
			break
		}
		if page.NextPageToken == "" {
			break
		}
		// Guard against a misbehaving server repeating the same page token forever.
		if page.NextPageToken == pageToken {
			return nil, fmt.Errorf("entries:list repeated nextPageToken %q", pageToken)
		}
		pageToken = page.NextPageToken
	}

	return entries, nil
}

func resolveAccessToken(ctx context.Context, explicit string) (string, error) {
	if t := strings.TrimSpace(explicit); t != "" {
		return t, nil
	}
	if t := strings.TrimSpace(os.Getenv("CLOUDSDK_AUTH_ACCESS_TOKEN")); t != "" {
		return t, nil
	}
	out, err := exec.CommandContext(ctx, "gcloud", "auth", "print-access-token").Output()
	if err != nil {
		return "", fmt.Errorf("resolve access token via gcloud auth print-access-token: %w (pass --access-token or set CLOUDSDK_AUTH_ACCESS_TOKEN)", err)
	}
	token := strings.TrimSpace(string(out))
	if token == "" {
		return "", errors.New("gcloud auth print-access-token returned an empty token")
	}
	return token, nil
}

// ExtractSeq extracts a monotonic sequence number from jsonPayload.seq or regex patterns in payload text.
func ExtractSeq(entry LogEntry) (uint64, bool) {
	if entry.JSONPayload != nil {
		if raw, ok := entry.JSONPayload["seq"]; ok {
			if seq, ok := parseSeqValue(raw); ok {
				return seq, true
			}
		}
	}

	for _, candidate := range candidateTextFields(entry) {
		if seq, ok := extractSeqFromText(candidate); ok {
			return seq, true
		}
	}
	return 0, false
}

func parseSeqValue(v any) (uint64, bool) {
	switch x := v.(type) {
	case json.Number:
		s := strings.TrimSpace(x.String())
		if seq, err := strconv.ParseUint(s, 10, 64); err == nil {
			return seq, true
		}
		if f, err := strconv.ParseFloat(s, 64); err == nil && f >= 0 && math.Trunc(f) == f {
			return uint64(f), true
		}
	case float64:
		if x >= 0 && math.Trunc(x) == x && x <= float64(math.MaxUint64) {
			return uint64(x), true
		}
	case int:
		if x >= 0 {
			return uint64(x), true
		}
	case int64:
		if x >= 0 {
			return uint64(x), true
		}
	case uint64:
		return x, true
	case string:
		if seq, err := strconv.ParseUint(strings.TrimSpace(x), 10, 64); err == nil {
			return seq, true
		}
	}
	return 0, false
}

func candidateTextFields(entry LogEntry) []string {
	var out []string
	if entry.TextPayload != "" {
		out = append(out, entry.TextPayload)
	}
	if entry.JSONPayload != nil {
		for _, key := range []string{"message", "log"} {
			if s, ok := entry.JSONPayload[key].(string); ok && s != "" {
				out = append(out, s)
			}
		}
	}
	return out
}

func extractSeqFromText(s string) (uint64, bool) {
	if m := seqJSONPattern.FindStringSubmatch(s); len(m) == 2 {
		if seq, err := strconv.ParseUint(m[1], 10, 64); err == nil {
			return seq, true
		}
	}
	if m := seqKVPattern.FindStringSubmatch(s); len(m) == 2 {
		if seq, err := strconv.ParseUint(m[1], 10, 64); err == nil {
			return seq, true
		}
	}
	return 0, false
}

// AnalyzeEntries computes exact seq accounting and correctness metrics over a slice of log entries.
func AnalyzeEntries(entries []LogEntry, opts AnalyzeOptions) (Report, error) {
	rep := Report{
		TotalEntries:        len(entries),
		SeverityCounts:      make(map[string]int),
		ResourceLabelCounts: make(map[string]int, len(requiredResourceLabels)),
	}
	for _, k := range requiredResourceLabels {
		rep.ResourceLabelCounts[k] = 0
	}

	seqCounts := make(map[uint64]int, len(entries))
	var obsMin, obsMax uint64
	hasObserved := false

	for _, e := range entries {
		sev := normalizeSeverity(e.Severity)
		rep.SeverityCounts[sev]++

		allLabels := true
		for _, k := range requiredResourceLabels {
			if e.Resource.Labels[k] != "" {
				rep.ResourceLabelCounts[k]++
			} else {
				allLabels = false
			}
		}
		if allLabels {
			rep.AllResourceLabelsCount++
		} else {
			rep.MissingResourceLabelsCount++
		}

		for k := range e.Labels {
			if strings.HasPrefix(k, "k8s-pod/") {
				rep.K8sPodLabelsCount++
				break
			}
		}

		switch payloadKind(e) {
		case "jsonPayload":
			rep.JSONPayloadCount++
		case "textPayload":
			rep.TextPayloadCount++
		default:
			rep.EmptyPayloadCount++
		}

		if hasSourceLocation(e.SourceLocation) {
			rep.SourceLocationCount++
		}

		payloadBytes := entryPayloadBytes(e)
		if payloadBytes > rep.MaxPayloadBytes {
			rep.MaxPayloadBytes = payloadBytes
		}
		if payloadBytes > criChunkBoundary {
			rep.PayloadsOver16KiB++
		}

		seq, hasSeq := ExtractSeq(e)
		if hasSeq {
			rep.WithSeq++
			seqCounts[seq]++
			if !hasObserved {
				obsMin, obsMax = seq, seq
				hasObserved = true
			} else {
				if seq < obsMin {
					obsMin = seq
				}
				if seq > obsMax {
					obsMax = seq
				}
			}
		} else {
			rep.WithoutSeq++
		}

		primaryText := entryPrimaryText(e)
		if primaryText != "" {
			if rawCRIPattern.MatchString(primaryText) {
				rep.RawCRIPrefixCount++
				if len(rep.RawCRISamples) < maxIssueSamples {
					rep.RawCRISamples = append(rep.RawCRISamples, truncatePreview(primaryText))
				}
			}
			// An entry carrying a seq belongs to a parent record; orphaned stack frames lack seq and begin with a continuation marker.
			if !hasSeq && isOrphanStackFrame(primaryText) {
				rep.OrphanedStackFrames++
				if len(rep.OrphanSamples) < maxIssueSamples {
					rep.OrphanSamples = append(rep.OrphanSamples, truncatePreview(primaryText))
				}
			}
		}
	}

	rep.UniqueSeq = len(seqCounts)

	var sortedSeqs []uint64
	if len(seqCounts) > 0 {
		sortedSeqs = make([]uint64, 0, len(seqCounts))
		for s, c := range seqCounts {
			sortedSeqs = append(sortedSeqs, s)
			if c > 1 {
				rep.DuplicateSeqIDs++
				rep.DuplicateEntries += c - 1
			}
		}
		slices.Sort(sortedSeqs)
		for _, s := range sortedSeqs {
			if c := seqCounts[s]; c > 1 {
				rep.DuplicateSamples = append(rep.DuplicateSamples, DuplicateSample{Seq: s, Count: c})
				if len(rep.DuplicateSamples) >= maxDuplicateSamples {
					break
				}
			}
		}
	}

	if hasObserved {
		minCopy, maxCopy := obsMin, obsMax
		rep.ObservedMinSeq = &minCopy
		rep.ObservedMaxSeq = &maxCopy
	}

	expMin, expMax, hasExpected, err := resolveExpectedRange(obsMin, obsMax, hasObserved, opts)
	if err != nil {
		return Report{}, err
	}

	if hasExpected {
		minCopy, maxCopy := expMin, expMax
		rep.ExpectedMinSeq = &minCopy
		rep.ExpectedMaxSeq = &maxCopy
		rep.ExpectedCount = expMax - expMin + 1
		rep.MissingSeq, rep.MissingRanges = computeMissingRanges(sortedSeqs, expMin, expMax)
		if rep.ExpectedCount > 0 {
			rep.LossPct = float64(rep.MissingSeq) / float64(rep.ExpectedCount) * 100
		}
	}
	if rep.WithSeq > 0 {
		rep.DuplicatePct = float64(rep.DuplicateEntries) / float64(rep.WithSeq) * 100
	}

	return rep, nil
}

func resolveExpectedRange(obsMin, obsMax uint64, hasObserved bool, opts AnalyzeOptions) (uint64, uint64, bool, error) {
	if opts.ExpectedMin == nil && opts.ExpectedMax == nil {
		return obsMin, obsMax, hasObserved, nil
	}
	var expMin, expMax uint64
	if opts.ExpectedMin != nil {
		expMin = *opts.ExpectedMin
	} else if hasObserved {
		expMin = obsMin
	} else {
		return 0, 0, false, errors.New("--expected-max requires --expected-min when no entries carry a seq")
	}
	if opts.ExpectedMax != nil {
		expMax = *opts.ExpectedMax
	} else if hasObserved {
		expMax = obsMax
	} else {
		return 0, 0, false, errors.New("--expected-min requires --expected-max when no entries carry a seq")
	}
	if expMax < expMin {
		return 0, 0, false, fmt.Errorf("expected-max (%d) must be >= expected-min (%d)", expMax, expMin)
	}
	return expMin, expMax, true, nil
}

// computeMissingRanges walks sorted observed seq IDs in O(U) to avoid per-ID iteration over huge gaps.
func computeMissingRanges(sortedSeqs []uint64, minSeq, maxSeq uint64) (uint64, string) {
	var missing uint64
	var parts []string
	extraRanges := 0

	recordGap := func(start, end uint64) {
		missing += end - start + 1
		if len(parts) < maxMissingRangesShow {
			if start == end {
				parts = append(parts, strconv.FormatUint(start, 10))
			} else {
				parts = append(parts, strconv.FormatUint(start, 10)+"-"+strconv.FormatUint(end, 10))
			}
		} else {
			extraRanges++
		}
	}

	cursor := minSeq
	exhausted := false
	for _, s := range sortedSeqs {
		if s < minSeq {
			continue
		}
		if s > maxSeq {
			break
		}
		if s > cursor {
			recordGap(cursor, s-1)
		}
		if s == math.MaxUint64 {
			exhausted = true
			break
		}
		cursor = s + 1
	}
	if !exhausted && cursor <= maxSeq {
		recordGap(cursor, maxSeq)
	}

	summary := strings.Join(parts, ", ")
	if extraRanges > 0 {
		summary += fmt.Sprintf(", ... (+%d more ranges)", extraRanges)
	}
	return missing, summary
}

// CompareEntries runs a deterministic field-by-field parity check across shared seq IDs.
func CompareEntries(baseline, candidate []LogEntry, opts CompareOptions) ParityReport {
	baseIdx := indexFirstBySeq(baseline)
	candIdx := indexFirstBySeq(candidate)

	ignoreLabels := make(map[string]struct{}, len(opts.IgnoreResourceLabels))
	for _, k := range opts.IgnoreResourceLabels {
		if k != "" {
			ignoreLabels[k] = struct{}{}
		}
	}

	rep := ParityReport{
		BaselineUniqueSeq:  len(baseIdx),
		CandidateUniqueSeq: len(candIdx),
	}

	shared := make([]uint64, 0, min(len(baseIdx), len(candIdx)))
	for seq := range baseIdx {
		if _, ok := candIdx[seq]; ok {
			shared = append(shared, seq)
		} else {
			rep.OnlyInBaseline++
		}
	}
	for seq := range candIdx {
		if _, ok := baseIdx[seq]; !ok {
			rep.OnlyInCandidate++
		}
	}
	slices.Sort(shared)
	rep.SharedSeq = len(shared)

	for _, seq := range shared {
		b := baseIdx[seq]
		c := candIdx[seq]

		var diffFields []string
		var details []string

		if bs, cs := normalizeSeverity(b.Severity), normalizeSeverity(c.Severity); bs != cs {
			rep.SeverityMismatches++
			diffFields = append(diffFields, "severity")
			details = append(details, fmt.Sprintf("severity: %s vs %s", bs, cs))
		}
		if bk, ck := payloadKind(b), payloadKind(c); bk != ck {
			rep.PayloadKindMismatches++
			diffFields = append(diffFields, "payload_kind")
			details = append(details, fmt.Sprintf("payload_kind: %s vs %s", bk, ck))
		}
		if !equalSourceLocation(b.SourceLocation, c.SourceLocation) {
			rep.SourceLocationMismatches++
			diffFields = append(diffFields, "source_location")
			details = append(details, fmt.Sprintf("source_location: %s vs %s", formatSourceLocation(b.SourceLocation), formatSourceLocation(c.SourceLocation)))
		}
		if !equalResourceLabels(b.Resource.Labels, c.Resource.Labels, ignoreLabels) {
			rep.ResourceLabelsMismatches++
			diffFields = append(diffFields, "resource.labels")
			details = append(details, fmt.Sprintf("resource.labels: %s vs %s", formatLabels(b.Resource.Labels, ignoreLabels), formatLabels(c.Resource.Labels, ignoreLabels)))
		}
		if bb, cb := canonicalPayloadBody(b), canonicalPayloadBody(c); bb != cb {
			rep.PayloadBodyMismatches++
			diffFields = append(diffFields, "payload_body")
			details = append(details, fmt.Sprintf("payload_body: %q vs %q", truncatePreview(bb), truncatePreview(cb)))
		}

		if len(diffFields) > 0 && len(rep.DiffSamples) < maxParityDiffSamples {
			rep.DiffSamples = append(rep.DiffSamples, ParityDiffSample{
				Seq:    seq,
				Fields: diffFields,
				Detail: strings.Join(details, "; "),
			})
		}
	}

	return rep
}

// EvaluateGates checks the report and optional parity results against configured failure gates.
func EvaluateGates(out VerifyOutput, opts GateOptions) []string {
	var failures []string
	checkReport := func(prefix string, r Report) {
		if opts.FailOnLoss && r.MissingSeq > 0 {
			failures = append(failures, fmt.Sprintf("%smissing %d seq entries (%.2f%% loss)", prefix, r.MissingSeq, r.LossPct))
		}
		if opts.FailOnDuplicates && r.DuplicateEntries > 0 {
			failures = append(failures, fmt.Sprintf("%sfound %d duplicate entries across %d seq IDs", prefix, r.DuplicateEntries, r.DuplicateSeqIDs))
		}
		if opts.FailOnOrphans && r.OrphanedStackFrames > 0 {
			failures = append(failures, fmt.Sprintf("%sdetected %d orphaned stack frames", prefix, r.OrphanedStackFrames))
		}
		if opts.FailOnRawCRI && r.RawCRIPrefixCount > 0 {
			failures = append(failures, fmt.Sprintf("%sdetected %d entries with unstripped CRI prefixes", prefix, r.RawCRIPrefixCount))
		}
	}

	if out.Candidate != nil {
		checkReport("baseline: ", out.Report)
		checkReport("candidate: ", *out.Candidate)
	} else {
		checkReport("", out.Report)
	}

	if opts.FailOnParityDiff && out.Parity != nil && out.Parity.HasDiffs() {
		p := out.Parity
		failures = append(failures, fmt.Sprintf(
			"parity diff detected across %d shared seq (severity=%d payload_kind=%d source_location=%d resource_labels=%d payload_body=%d)",
			p.SharedSeq, p.SeverityMismatches, p.PayloadKindMismatches, p.SourceLocationMismatches, p.ResourceLabelsMismatches, p.PayloadBodyMismatches,
		))
	}
	return failures
}

// FormatText renders a human-readable report suitable for terminal output and PR summaries.
func FormatText(out VerifyOutput) string {
	var sb strings.Builder
	if out.Candidate != nil {
		sb.WriteString("=== Baseline Report ===\n")
		writeReportText(&sb, out.Report)
		sb.WriteString("\n=== Candidate Report ===\n")
		writeReportText(&sb, *out.Candidate)
	} else {
		writeReportText(&sb, out.Report)
	}
	if out.Parity != nil {
		sb.WriteString("\n=== Parity Comparison ===\n")
		writeParityText(&sb, *out.Parity)
	}
	return sb.String()
}

func writeReportText(sb *strings.Builder, r Report) {
	fmt.Fprintf(sb, "Entries: total=%d with_seq=%d without_seq=%d unique_seq=%d\n",
		r.TotalEntries, r.WithSeq, r.WithoutSeq, r.UniqueSeq)
	if r.ExpectedMinSeq != nil && r.ExpectedMaxSeq != nil {
		fmt.Fprintf(sb, "Seq Range: expected=[%d..%d] (%d) missing=%d (%.2f%%) duplicates=%d (%.2f%%, %d seq IDs)\n",
			*r.ExpectedMinSeq, *r.ExpectedMaxSeq, r.ExpectedCount,
			r.MissingSeq, r.LossPct, r.DuplicateEntries, r.DuplicatePct, r.DuplicateSeqIDs)
	} else {
		fmt.Fprintf(sb, "Seq Range: none observed (duplicates=%d)\n", r.DuplicateEntries)
	}
	if r.MissingRanges != "" {
		fmt.Fprintf(sb, "Missing Seq Ranges: %s\n", r.MissingRanges)
	}
	if len(r.DuplicateSamples) > 0 {
		parts := make([]string, 0, len(r.DuplicateSamples))
		for _, d := range r.DuplicateSamples {
			parts = append(parts, fmt.Sprintf("%d (x%d)", d.Seq, d.Count))
		}
		fmt.Fprintf(sb, "Duplicate Seq Samples: %s\n", strings.Join(parts, ", "))
	}

	sevKeys := slices.Sorted(maps.Keys(r.SeverityCounts))
	sevParts := make([]string, 0, len(sevKeys))
	for _, k := range sevKeys {
		sevParts = append(sevParts, fmt.Sprintf("%s=%d", k, r.SeverityCounts[k]))
	}
	fmt.Fprintf(sb, "Severity: %s\n", strings.Join(sevParts, " "))

	resParts := make([]string, 0, len(requiredResourceLabels))
	for _, k := range requiredResourceLabels {
		resParts = append(resParts, fmt.Sprintf("%s=%d", k, r.ResourceLabelCounts[k]))
	}
	fmt.Fprintf(sb, "Resource Labels: all=%d missing=%d (%s) k8s_pod_labels=%d\n",
		r.AllResourceLabelsCount, r.MissingResourceLabelsCount, strings.Join(resParts, " "), r.K8sPodLabelsCount)

	fmt.Fprintf(sb, "Payloads: json=%d text=%d empty=%d source_location=%d max_bytes=%d over_16kib=%d\n",
		r.JSONPayloadCount, r.TextPayloadCount, r.EmptyPayloadCount, r.SourceLocationCount, r.MaxPayloadBytes, r.PayloadsOver16KiB)

	fmt.Fprintf(sb, "Anomalies: orphaned_stack_frames=%d raw_cri_prefix=%d\n",
		r.OrphanedStackFrames, r.RawCRIPrefixCount)
	for _, s := range r.OrphanSamples {
		fmt.Fprintf(sb, "  orphan sample: %q\n", s)
	}
	for _, s := range r.RawCRISamples {
		fmt.Fprintf(sb, "  raw CRI sample: %q\n", s)
	}
}

func writeParityText(sb *strings.Builder, p ParityReport) {
	fmt.Fprintf(sb, "Seq Coverage: baseline=%d candidate=%d shared=%d only_baseline=%d only_candidate=%d\n",
		p.BaselineUniqueSeq, p.CandidateUniqueSeq, p.SharedSeq, p.OnlyInBaseline, p.OnlyInCandidate)
	fmt.Fprintf(sb, "Mismatches: severity=%d payload_kind=%d source_location=%d resource_labels=%d payload_body=%d\n",
		p.SeverityMismatches, p.PayloadKindMismatches, p.SourceLocationMismatches, p.ResourceLabelsMismatches, p.PayloadBodyMismatches)
	for _, s := range p.DiffSamples {
		fmt.Fprintf(sb, "  diff seq=%d [%s]: %s\n", s.Seq, strings.Join(s.Fields, ","), s.Detail)
	}
}

func indexFirstBySeq(entries []LogEntry) map[uint64]LogEntry {
	idx := make(map[uint64]LogEntry, len(entries))
	for _, e := range entries {
		if seq, ok := ExtractSeq(e); ok {
			if _, exists := idx[seq]; !exists {
				idx[seq] = e
			}
		}
	}
	return idx
}

func normalizeSeverity(s string) string {
	s = strings.ToUpper(strings.TrimSpace(s))
	if s == "" {
		return "DEFAULT"
	}
	return s
}

func payloadKind(e LogEntry) string {
	if len(e.JSONPayload) > 0 {
		return "jsonPayload"
	}
	if e.TextPayload != "" {
		return "textPayload"
	}
	return "empty"
}

func hasSourceLocation(sl *SourceLocation) bool {
	return sl != nil && (sl.File != "" || sl.Line != "" || sl.Function != "")
}

func equalSourceLocation(a, b *SourceLocation) bool {
	if !hasSourceLocation(a) && !hasSourceLocation(b) {
		return true
	}
	if !hasSourceLocation(a) || !hasSourceLocation(b) {
		return false
	}
	return a.File == b.File && a.Line == b.Line && a.Function == b.Function
}

func formatSourceLocation(sl *SourceLocation) string {
	if !hasSourceLocation(sl) {
		return "<none>"
	}
	return fmt.Sprintf("%s:%s(%s)", sl.File, sl.Line, sl.Function)
}

func equalResourceLabels(a, b map[string]string, ignore map[string]struct{}) bool {
	for k, va := range a {
		if _, skip := ignore[k]; skip {
			continue
		}
		if b[k] != va {
			return false
		}
	}
	for k, vb := range b {
		if _, skip := ignore[k]; skip {
			continue
		}
		if a[k] != vb {
			return false
		}
	}
	return true
}

func formatLabels(labels map[string]string, ignore map[string]struct{}) string {
	keys := slices.Sorted(maps.Keys(labels))
	var parts []string
	for _, k := range keys {
		if _, skip := ignore[k]; skip {
			continue
		}
		parts = append(parts, k+"="+labels[k])
	}
	return "{" + strings.Join(parts, ",") + "}"
}

func decodeJSON(r io.Reader, dst any) error {
	dec := json.NewDecoder(r)
	dec.UseNumber()
	return dec.Decode(dst)
}

func entryPrimaryText(e LogEntry) string {
	if fields := candidateTextFields(e); len(fields) > 0 {
		return fields[0]
	}
	return ""
}

func entryPayloadBytes(e LogEntry) int {
	if len(e.JSONPayload) > 0 {
		if b, err := json.Marshal(e.JSONPayload); err == nil {
			return len(b)
		}
	}
	return len(e.TextPayload)
}

// canonicalPayloadBody normalizes structured JSON and raw JSON text payloads so body diffs reflect content changes rather than key ordering.
func canonicalPayloadBody(e LogEntry) string {
	if len(e.JSONPayload) > 0 {
		if b, err := json.Marshal(e.JSONPayload); err == nil {
			return string(b)
		}
	}
	trimmed := strings.TrimRight(e.TextPayload, "\r\n")
	if strings.HasPrefix(trimmed, "{") && strings.HasSuffix(trimmed, "}") {
		var parsed map[string]any
		if err := decodeJSON(strings.NewReader(trimmed), &parsed); err == nil {
			if b, err := json.Marshal(parsed); err == nil {
				return string(b)
			}
		}
	}
	return trimmed
}

func isOrphanStackFrame(text string) bool {
	return orphanPattern.MatchString(text)
}

func truncatePreview(s string) string {
	s = strings.ReplaceAll(s, "\r", "")
	s = strings.ReplaceAll(s, "\n", `\n`)
	if len(s) <= maxSamplePreviewLen {
		return s
	}
	return s[:maxSamplePreviewLen] + "..."
}
