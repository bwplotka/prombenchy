package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
)

func main() {
	if err := run(context.Background(), os.Args[1:], os.Stdout, os.Stderr); err != nil {
		fmt.Fprintf(os.Stderr, "error: %v\n", err)
		os.Exit(1)
	}
}

func run(ctx context.Context, args []string, stdout, stderr io.Writer) error {
	fs := flag.NewFlagSet("verify", flag.ContinueOnError)
	fs.SetOutput(stderr)

	inputFile := fs.String("input-file", "", "Path to exported Cloud Logging JSON file (NDJSON, JSON array, or {\"entries\":[...]}).")
	project := fs.String("project", "", "GCP project ID for Cloud Logging API queries (defaults to PROJECT_ID or GOOGLE_CLOUD_PROJECT).")
	cluster := fs.String("cluster", "", "Filter by resource.labels.cluster_name.")
	namespace := fs.String("namespace", "", "Filter by resource.labels.namespace_name.")
	pod := fs.String("pod", "", "Filter by resource.labels.pod_name.")
	start := fs.String("start", "", "Inclusive RFC3339 start timestamp filter.")
	end := fs.String("end", "", "Inclusive RFC3339 end timestamp filter.")
	filter := fs.String("filter", "", "Additional Cloud Logging filter expression.")
	apiBaseURL := fs.String("api-base-url", defaultAPIBaseURL, "Cloud Logging API base URL.")
	accessToken := fs.String("access-token", "", "OAuth2 bearer token (falls back to CLOUDSDK_AUTH_ACCESS_TOKEN, then gcloud auth print-access-token).")
	pageSize := fs.Int("page-size", defaultPageSize, "Page size for Cloud Logging entries:list requests.")
	maxEntries := fs.Int("max-entries", 0, "Maximum entries to fetch from Cloud Logging (0 = unlimited).")

	expectedMin := fs.Int64("expected-min", -1, "Override minimum expected seq ID (-1 uses observed minimum).")
	expectedMax := fs.Int64("expected-max", -1, "Override maximum expected seq ID (-1 uses observed maximum).")

	compareFile := fs.String("compare-file", "", "Candidate exported JSON file for field-by-field parity comparison.")
	compareNamespace := fs.String("compare-namespace", "", "Candidate Kubernetes namespace in Cloud Logging for parity comparison.")

	format := fs.String("format", "text", "Output format: text or json.")
	failOnLoss := fs.Bool("fail-on-loss", false, "Exit non-zero if any seq ID in the expected range is missing.")
	failOnDuplicates := fs.Bool("fail-on-duplicates", false, "Exit non-zero if duplicate seq IDs are observed.")
	failOnOrphans := fs.Bool("fail-on-orphans", false, "Exit non-zero if orphaned multiline stack frames are detected.")
	failOnRawCRI := fs.Bool("fail-on-raw-cri", false, "Exit non-zero if unstripped CRI prefixes are detected.")
	failOnParityDiff := fs.Bool("fail-on-parity-diff", false, "Exit non-zero if parity comparison finds mismatches.")

	if err := fs.Parse(args); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			return nil
		}
		return err
	}
	if *format != "text" && *format != "json" {
		return fmt.Errorf("invalid --format %q (expected text or json)", *format)
	}
	if *compareFile != "" && *compareNamespace != "" {
		return errors.New("specify at most one of --compare-file or --compare-namespace")
	}

	analyzeOpts, err := buildAnalyzeOptions(*expectedMin, *expectedMax)
	if err != nil {
		return err
	}

	resolvedProject := firstNonEmpty(*project, os.Getenv("PROJECT_ID"), os.Getenv("GOOGLE_CLOUD_PROJECT"))
	baseListOpts := ListOptions{
		APIBaseURL:  *apiBaseURL,
		Project:     resolvedProject,
		Cluster:     *cluster,
		Namespace:   *namespace,
		Pod:         *pod,
		Start:       *start,
		End:         *end,
		Filter:      *filter,
		AccessToken: *accessToken,
		PageSize:    *pageSize,
		MaxEntries:  *maxEntries,
	}

	var baselineEntries []LogEntry
	if *inputFile != "" {
		baselineEntries, err = LoadEntriesFromFile(*inputFile)
	} else {
		baselineEntries, err = ListEntries(ctx, baseListOpts)
	}
	if err != nil {
		return fmt.Errorf("load baseline entries: %w", err)
	}

	baseReport, err := AnalyzeEntries(baselineEntries, analyzeOpts)
	if err != nil {
		return fmt.Errorf("analyze baseline entries: %w", err)
	}

	out := VerifyOutput{Report: baseReport}

	if *compareFile != "" || *compareNamespace != "" {
		var candEntries []LogEntry
		var compareOpts CompareOptions
		if *compareFile != "" {
			candEntries, err = LoadEntriesFromFile(*compareFile)
		} else {
			candListOpts := baseListOpts
			candListOpts.Namespace = *compareNamespace
			candEntries, err = ListEntries(ctx, candListOpts)
			// Parallel benchmark scenarios run in separate namespaces, so ignore namespace_name when comparing across namespaces.
			if *compareNamespace != *namespace {
				compareOpts.IgnoreResourceLabels = []string{"namespace_name"}
			}
		}
		if err != nil {
			return fmt.Errorf("load candidate entries: %w", err)
		}

		candReport, err := AnalyzeEntries(candEntries, analyzeOpts)
		if err != nil {
			return fmt.Errorf("analyze candidate entries: %w", err)
		}
		parity := CompareEntries(baselineEntries, candEntries, compareOpts)
		out.Candidate = &candReport
		out.Parity = &parity
	}

	switch *format {
	case "json":
		enc := json.NewEncoder(stdout)
		enc.SetIndent("", "  ")
		if err := enc.Encode(out); err != nil {
			return fmt.Errorf("encode json output: %w", err)
		}
	case "text":
		if _, err := io.WriteString(stdout, FormatText(out)); err != nil {
			return fmt.Errorf("write text output: %w", err)
		}
	}

	gateFailures := EvaluateGates(out, GateOptions{
		FailOnLoss:       *failOnLoss,
		FailOnDuplicates: *failOnDuplicates,
		FailOnOrphans:    *failOnOrphans,
		FailOnRawCRI:     *failOnRawCRI,
		FailOnParityDiff: *failOnParityDiff,
	})
	if len(gateFailures) > 0 {
		return fmt.Errorf("verification gates failed: %s", strings.Join(gateFailures, "; "))
	}
	return nil
}

func buildAnalyzeOptions(expectedMin, expectedMax int64) (AnalyzeOptions, error) {
	var opts AnalyzeOptions
	if expectedMin < -1 {
		return opts, fmt.Errorf("--expected-min must be >= 0 (got %d)", expectedMin)
	}
	if expectedMax < -1 {
		return opts, fmt.Errorf("--expected-max must be >= 0 (got %d)", expectedMax)
	}
	if expectedMin >= 0 {
		v := uint64(expectedMin)
		opts.ExpectedMin = &v
	}
	if expectedMax >= 0 {
		v := uint64(expectedMax)
		opts.ExpectedMax = &v
	}
	return opts, nil
}

func firstNonEmpty(vals ...string) string {
	for _, v := range vals {
		if strings.TrimSpace(v) != "" {
			return strings.TrimSpace(v)
		}
	}
	return ""
}
