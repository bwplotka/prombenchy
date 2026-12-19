# prombenchy/storage-microbench

Self-contained Rust microbenchmark suite (`benchfmt.rs` + `benchstat`) for evaluating columnar Vortex (`0.97.0`) schemas and storage layouts for [prometheus-community/prometheus.rs#18](https://github.com/prometheus-community/prometheus.rs/issues/18) and `promql-rs`'s `SeriesSource` boundary.

Unlike the GKE agent scenarios in the root directory and `logging/`, this scenario runs locally with zero cluster infrastructure.

## Dimensions tested

- **15 layouts** (covering sample-per-row vs typed chunk-per-row vs two-table vs normalized OTAP, wide vs hybrid Map vs dynamic/hot-only/unshredded Parquet Variant labels, and Arrow-backed vs Vortex-native construction):
  - `sample_wide`: 1 row per sample; `__name__`, `series_id`, `timestamp_ms`, `value`, nullable `histogram`, and nullable `lbl_<k>` for every label.
  - `sample_hybrid`: 1 row per sample; 5 promoted hot `lbl_<k>` columns + `lbl__extra: Map<Utf8, Utf8>`.
  - `sample_shredded_variant`: 1 row per sample; `labels: ParquetVariant` shredded dynamically at >=5% row frequency.
  - `chunk120_wide`: 1 row per series chunk (up to 120 samples, TSDB-like); `min_ts`, `max_ts`, `samples: List<Struct<timestamp, value>>`, wide `lbl_<k>`.
  - `chunk120_split_wide`: 1 row per series chunk (up to 120 samples); separate `timestamps: List<Timestamp(ms)>` and `values: List<Float64>` zipped zero-copy into `promql-rs` `List<Struct>`, wide `lbl_<k>`.
  - `chunk120_hybrid`: 1 row per series chunk (up to 120 samples); `samples: List<Struct<timestamp, value>>`, 5 hot `lbl_<k>` + `lbl__extra: Map<Utf8, Utf8>`.
  - `chunk2h_wide`: 1 row per full-partition series chunk (1 sample on `l0_1s`, 480 samples on `l1_2h`); `samples: List<Struct<timestamp, value>>`, wide `lbl_<k>`.
  - `chunk2h_hybrid`: 1 row per full-partition series chunk; `samples: List<Struct<timestamp, value>>`, 5 hot `lbl_<k>` + `lbl__extra: Map<Utf8, Utf8>`.
  - `chunk2h_shredded_variant`: 1 row per full-partition series chunk; `__name__`, `series_id`, `min_ts`, `max_ts`, `labels: ParquetVariant` shredded dynamically at >=5% row frequency, `samples: List<Struct<timestamp, value>>`.
  - `chunk2h_hot_variant`: 1 row per full-partition series chunk; `labels: ParquetVariant` shredded on configured fixed hot labels only (`cluster`, `namespace`, `job`, `instance`, `pod`) with all other labels in the unshredded binary Variant `value` blob, single-pass residual decode, and zero-reshred L0 concat.
  - `chunk2h_unshredded_variant`: 1 row per full-partition series chunk; 4-column unshredded Variant schema (`__name__`, `series_id`, unshredded `labels: ParquetVariant`, `samples: List<Struct<timestamp, value>>`, no top-level `min_ts`/`max_ts`) built via Arrow `RecordBatch`.
  - `chunk2h_unshredded_variant_native`: identical 4-column unshredded Variant schema (`__name__: Utf8`, `series_id: U64`, `labels: Variant`, `samples: List<Struct<timestamp: I64, value: F64>>`) built directly as native Vortex arrays without Arrow on write or L0 merge.
  - `two_table`: `series.vortex` (1 row per series, wide labels) + `samples.vortex` (fixed 4-column `series_ordinal, timestamp_ms, value, histogram`).
  - `two_table_hybrid`: `series.vortex` (1 row per series, 5 hot `lbl_<k>` + `lbl__extra: Map<Utf8, Utf8>`) + `samples.vortex` (fixed 4-column).
  - `otap`: 4-table normalized OpenTelemetry Arrow Protocol metrics schema (`univariate_metrics`, `resource_attrs`, `number_data_points`, `number_dp_attrs`), matching `open-telemetry/otel-arrow` and `prometheus/scrape.rs`.
- **Partition windows**:
  - `l0_1s` (1 sample/series, fresh flush)
  - `l0_1m` (4 samples/series, 1m @ 15s)
  - `l0_5m` (20 samples/series, 5m @ 15s)
  - `l1_2h` (480 samples/series, 2h compacted partition @ 15s)
- **Label-space profiles**:
  - `normal27`: 4 metric families, 5 hot + 22 metric-specific labels (27 label columns).
  - `wide200`: 20 metric families, 5 hot + 195 metric-specific labels (200 sparse label columns, ~95% null per column, with `handler` at 2.5% row frequency so it stays unshredded below the 5% Variant shredding threshold).
- **Value profiles**:
  - `mixed`: 40% integer monotonic counters with resets, 25% decimal counters, 20% noisy full-precision `f64` gauges, 15% constant/step gauges with `STALE_NAN` (`0x7ff0_0000_0000_0002`) tails, +/-50ms scrape jitter.
  - `counters`: integer/decimal counters and constant gauges.
- **Vortex compression presets**:
  - `default`: BtrBlocks adaptive compressor (ALP, FastLanes, RunEnd, Dict, FSST).
  - `compact`: Pco for numerics + Zstd for strings and binary.
- **Operations benchmarked**:
  - `Write`: write latency (`sec/op`), heap allocations (`B/op`, `allocs/op`), `bytes/sample`, and `file-bytes/op` (isolates `Arrow -> Vortex` conversion + compression vs direct Vortex-native write).
  - `EncodeWrite`: end-to-end encode + write latency and allocations from raw Rust series structs to Vortex bytes.
  - `ScanToPromql`: Vortex scan with predicate/projection pushdown converting to canonical 5-column `promql-rs` `RecordBatch`es across `selective_hot` (`namespace="ns-0"`), `selective_rare` (`handler="promql"`), and `broad` (`__name__="http_requests_total"`).
  - `TimeRangePrune`: 15-minute time-range query (12.5% selectivity) over a 2h partition with ephemeral series churn (8 x 15m slots), comparing top-level `min_ts`/`max_ts` zone-map pruning against schemas that must decode `samples` to filter timestamps.
  - `UnifyMergeL0`: reading 4 disjoint-label L0 shards, unifying their schemas (or re-shredding variants), and writing one combined L1 file.

## Prerequisites

- Rust 1.95+ (edition 2024)
- `libclang-dev` on Linux (required by `custom-labels`, pulled in by `vortex-io 0.97.0`)
- [`benchstat`](https://pkg.go.dev/golang.org/x/perf/cmd/benchstat) (`go install golang.org/x/perf/cmd/benchstat@latest`) for side-by-side comparison tables

## Usage

```bash
cd storage-microbench

# Run STALE_NAN bit-preservation, query correctness, and L0 unification tests across all 10 layouts:
make test

# Print STALE_NAN verification and per-column byte breakdowns:
make inspect

# Run benchfmt + benchstat across all layouts (filter dimensions via env vars):
make bench PROFILES=normal27,wide200 WINDOWS=l0_1s,l0_5m,l1_2h PRESETS=default,compact

# Run a targeted subset quickly:
make bench \
  PROFILES=wide200 \
  WINDOWS=l0_1s,l1_2h \
  LAYOUTS=sample_wide,chunk2h_wide,chunk2h_shredded_variant,two_table,otap \
  BENCH_FILTER='Write|ScanToPromql|UnifyMergeL0'
```
