# prombenchy/logging

Logging benchmark suite mirroring the root metrics `prombenchy` setup on a dedicated GKE cluster (`bwplotka-logbench` by default, with GKE built-in `--logging=NONE` so system `fluentbit-gke` does not interfere).

Each scenario runs on its own dedicated `n2-highmem-8` node pool with:
- A deterministic Go log generator (`tools/loggen`) writing realistic GKE containerd CRI-formatted mixed JSON, glog, and plain log lines to `/var/log/bench/workload.log` at a configurable rate (`LOGGEN_RATE_MBPS`, default `5` MB/s, tunable to `20` MB/s).
- A single collector DaemonSet tailing `/var/log/bench/workload.log`, parsing containerd CRI framing, attaching GCP `k8s_container` metadata, and exporting logs to Google Cloud (`logging.googleapis.com` or `telemetry.googleapis.com:443`).
- Core Prometheus + Parca + kube-state-metrics in `core` namespace (shared from `../manifests/core`) collecting cAdvisor CPU, working set memory, RSS, wire egress, and collector self-metrics.

## Scenarios

- `manifests/scenarios/fluentbit`: C Fluent Bit v3.2 configured in GKE Node Logging V3 style (`tail` + `containerd`/`glog`/`json` parsers + per-record Lua normalization + `out_stackdriver` to GCP Cloud Logging).
- `manifests/scenarios/otap-rust`: Rust OTAP Dataflow Engine (`df_engine` from `open-telemetry/otel-arrow` PR #4945 with `--features experimental-filelog,gcp-auth`) running `filelog` -> `log_parser` -> `attribute` -> `batch` -> `otlp_grpc` (`telemetry.googleapis.com:443`).
- `manifests/scenarios/otel-collector`: Go OpenTelemetry Collector Contrib running `filelog` (CRI regex parser) -> `resource` -> `batch` -> `otlp` (`telemetry.googleapis.com:443` via `googleclientauth`).

## Usage

```bash
cd logging

# 1. Bootstrap a dedicated GKE cluster (grants logging.logWriter + telemetry.logsWriter).
make cluster-setup CLUSTER_NAME=bwplotka-logbench

# 2. Start scenarios in parallel (each gets an isolated node pool and namespace).
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit      SCENARIO=./manifests/scenarios/fluentbit      LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otap-rust      SCENARIO=./manifests/scenarios/otap-rust      LOGGEN_RATE_MBPS=5
make start CLUSTER_NAME=bwplotka-logbench BENCH_NAME=otel-collector SCENARIO=./manifests/scenarios/otel-collector LOGGEN_RATE_MBPS=5

# 3. Stop scenarios or destroy the cluster when done.
make stop CLUSTER_NAME=bwplotka-logbench BENCH_NAME=fluentbit SCENARIO=./manifests/scenarios/fluentbit
make cluster-destroy CLUSTER_NAME=bwplotka-logbench
```
