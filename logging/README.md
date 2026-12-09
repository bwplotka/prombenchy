# prombenchy/logging

Logging benchmark suite mirroring the root metrics `prombenchy` setup on a dedicated GKE cluster (`bwplotka-logbench` by default, with GKE built-in `--logging=NONE` so system `fluentbit-gke` does not interfere).

Each scenario runs on its own dedicated `n2-highmem-8` node pool with identical container resource requests/limits (`500m`/`2` CPU, `128Mi`/`1Gi` memory), durable hostPath state directories, and gzip compression enabled:
- A deterministic Go log generator (`tools/loggen`) writing realistic-entropy containerd CRI-formatted mixed JSON, glog, and plain log lines to `/var/log/bench/workload.log` at a configurable rate (`LOGGEN_RATE_MBPS`, default `5` MB/s). Core Prometheus scrapes `loggen` (`loggen_lines_total`, `loggen_bytes_total`) to record exact offered load.
- A single collector DaemonSet tailing `/var/log/bench/workload.log`, stripping containerd CRI framing (`timestamp`, `stream`, `message` -> `body`), attaching static `k8s_container` metadata, persisting offsets to a durable `hostPath` state directory, and exporting gzip-compressed logs to Google Cloud (`logging.googleapis.com` or `telemetry.googleapis.com:443`).
- Core Prometheus + Parca + kube-state-metrics in `core` namespace (shared from `../manifests/core`) collecting full-container cAdvisor CPU, working set memory, RSS, wire egress, `loggen` offered load, and collector self-metrics.

## Scenarios

- `manifests/scenarios/fluentbit`: C Fluent Bit 5.2 (`tail` + `containerd` parser + SQLite offset DB + `out_stackdriver` with `compress: gzip` to GCP Cloud Logging) — apples-to-apples CRI-only baseline.
- `manifests/scenarios/otap-rust`: Rust OTAP Dataflow Engine (`df_engine` built with `--features experimental-filelog,gcp-auth` from `open-telemetry/otel-arrow` `main` + pending optimization PRs `#5023`, `#5024`, `#5025`, `#5054`, `#5055`) running `filelog` (durable WAL checkpoint + bounded multi-in-flight batching) -> `log_parser` (CRI regex) -> `attribute` -> `batch` -> `otlp_grpc` (`compression: gzip` to `telemetry.googleapis.com:443`).
- `manifests/scenarios/otel-collector`: Go OpenTelemetry Collector Contrib 0.166.0 running `file_log` (CRI regex parser + `file_storage` offset persistence) -> `resource` -> `batch` -> `otlp_grpc` (`compression: gzip` to `telemetry.googleapis.com:443` via `google_client_auth`).
- `manifests/scenarios/fluentbit-gke-prod`: Production GKE 1.37 reference (`gke-release/fluent-bit:v4.2.8-gke.10` + `gke-release/fluentbit-lua-filters:20260915_2303_RC0`) running the full GKE filter chain (`multiline` Go + `glog`/`tsl_tf_cpp`/`json` parsers + `modify` + `kubernetes` filter + real GKE `parser.lua` `processRecord` + `out_stackdriver` without gzip). Not directly comparable on per-record work to the CRI-only baseline; measures the real production GKE agent cost on the same log stream.
- `manifests/scenarios/otap-rust-gke-prod`: GKE-prod-like Rust OTAP pipeline matching the subset supported by `otel-arrow` today: `filelog` (RE2 multiline framing + durable WAL) -> `cri_parser` -> `glog_parser` -> `tsl_tf_cpp_parser` -> `json_parser` (severity extraction) -> `transform` (OPL severity normalization + `compute.googleapis.com/resource_name` attribute) -> `attribute` -> `batch` -> `otlp_grpc` (`gzip`). Remaining parity gaps vs `fluentbit-gke-prod`: JSON key unpacking into structured `jsonPayload`/attributes, dynamic K8s API metadata (`k8sattributes`), and glog `sourceLocation` extraction.

## Known Upstream `otel-arrow` Limitations

The benchmark pipeline is aligned to the common subset supported by `open-telemetry/otel-arrow` PR #4945 today. The following production node-logging capabilities are not yet supported in `otel-arrow` and remain upstream work:
- **Log rotation & multi-file/glob discovery**: `experimental-filelog` only accepts a single literal file path (`follow_symlinks: false`), parks discovery permanently after admitting that file, and rejects `rotation.on_truncate: read_new`. Kubelet-style log rotation (10 MiB x 5 files) and `/var/log/containers/*.log` globbing cannot be benchmarked against `otap-rust` yet.
- **Single-core filelog**: `filelog` currently requires `num_cores == 1`. Bounded multi-in-flight batch pipelining (`batch.max_in_flight: 8` from pending PR `#5025`) is enabled in the combined future build so smaller batches (`batch.max_records: 1000`) sustain 5 MB/s over WAN RTT.
- **Structured body parsing & K8s metadata enrichment**: `log_parser` maps only `body`, `timestamp`, and `severity` (no arbitrary JSON-to-attributes/map unpacking or conditional JSON/glog fallback), and there is no `k8sattributes` processor for dynamic pod metadata.
- **CRI partial-line (`P`) reassembly with idle flush**: `framing.force_flush_period` must currently be `0s`.

## Usage

```bash
cd logging

# 1. Bootstrap a dedicated GKE cluster (grants logging.logWriter + telemetry.logsWriter).
make cluster-setup CLUSTER_NAME=bwplotka-logbench

# 2. Start scenarios in parallel (each gets an isolated node pool and namespace).
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit          SCENARIO=./manifests/scenarios/fluentbit          LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otap-rust          SCENARIO=./manifests/scenarios/otap-rust          LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otel-collector     SCENARIO=./manifests/scenarios/otel-collector     LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit-gke-prod SCENARIO=./manifests/scenarios/fluentbit-gke-prod LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otap-rust-gke-prod SCENARIO=./manifests/scenarios/otap-rust-gke-prod LOGGEN_RATE_MBPS=5

# 3. Stop scenarios or destroy the cluster when done.
make stop CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit SCENARIO=./manifests/scenarios/fluentbit
make cluster-destroy CLUSTER_NAME=bwplotka-logbench
```

## Verification

`tools/verify` checks end-to-end delivery accounting (`seq` gaps and duplicates), payload correctness (severity, `k8s_container` resource labels, `k8s-pod/*` labels, `jsonPayload` vs `textPayload`, `sourceLocation`, orphaned multiline stack frames, unstripped CRI prefixes, and >16 KiB payloads), and field-by-field parity between two scenarios.

```bash
cd logging

# Verify a live scenario in Cloud Logging (uses PROJECT_ID / GOOGLE_CLOUD_PROJECT and gcloud auth by default).
make verify CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otap-rust-gke-prod \
  VERIFY_ARGS="--start 2026-04-10T00:00:00Z --end 2026-04-10T00:05:00Z --fail-on-loss --fail-on-orphans --fail-on-raw-cri"

# Compare baseline vs candidate namespaces across shared seq IDs.
make verify CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit-gke-prod \
  VERIFY_ARGS="--compare-namespace otap-rust-gke-prod --start 2026-04-10T00:00:00Z --format json"

# Verify exported Cloud Logging JSON files (NDJSON, JSON array, or {"entries":[...]}).
make verify VERIFY_ARGS="--input-file /tmp/fluentbit.ndjson --compare-file /tmp/otap.ndjson --fail-on-parity-diff"
```
