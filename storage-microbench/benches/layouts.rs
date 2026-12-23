//! Columnar Vortex schema and layout microbenchmarks for Prometheus.rs.
//!
//! Recommended CLI invocation (for side-by-side `benchstat` comparisons across layouts):
//! ```bash
//! ./scripts/run-benchstat.sh
//! ```
//! Or run a single layout directly:
//! ```bash
//! LAYOUT=chunk2h_shredded_variant cargo bench --bench layouts -- \
//!   -bench . -benchmem -benchtime 200ms -count 6 | tee results/chunk2h_shredded_variant.txt
//! ```

use std::hint::black_box;

use benchfmt::{ProcessAlloc, Suite};
use prombenchy_storage_microbench::dataset::{Dataset, LabelProfile, ValueProfile, Window};
use prombenchy_storage_microbench::layouts::{
    Layout, SHRED_PROMOTION_THRESHOLD, build_layout_input,
};
use prombenchy_storage_microbench::promql_scan::{
    QueryKind, expected_query_counts, expected_time_range_counts, scan_time_range_to_promql,
    scan_to_promql,
};
use prombenchy_storage_microbench::unify::unify_merge_l0_shards;
use prombenchy_storage_microbench::vortex_io::{Preset, write_layout};
use vortex::VortexSessionDefault;
use vortex::session::VortexSession;

// Count allocations across all threads because Vortex runs write compression and scan tasks on
// Tokio worker threads via `spawn_cpu`, which thread-local `CountingAlloc` misses.
#[global_allocator]
static ALLOC: ProcessAlloc = ProcessAlloc::new();

fn parse_env_list<T: Copy>(var: &str, default: &[T], parse: fn(&str) -> Option<T>) -> Vec<T> {
    match std::env::var(var) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(|s| parse(s.trim()).unwrap_or_else(|| panic!("unknown {var} entry: {}", s.trim())))
            .collect(),
        _ => default.to_vec(),
    }
}

fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = rt.enter();
    let session = VortexSession::default();

    // When LAYOUT is set to a single layout name, omit `/layout=...` from benchmark names and emit
    // a `layout: <name>` benchfmt header tag so `benchstat -col layout` compares layouts side by side.
    let single_layout = std::env::var("LAYOUT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| Layout::from_name(s.trim()).unwrap_or_else(|| panic!("unknown LAYOUT: {s}")));
    let layouts: Vec<Layout> = match single_layout {
        Some(l) => vec![l],
        None => Layout::ALL.to_vec(),
    };

    let num_series: usize = std::env::var("SERIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000);
    let windows = parse_env_list("WINDOWS", &Window::ALL, Window::from_name);
    let profiles = parse_env_list("PROFILES", &LabelProfile::ALL, LabelProfile::from_name);
    let values = parse_env_list("VALUES", &[ValueProfile::Mixed], ValueProfile::from_name);
    let presets = parse_env_list("PRESETS", &Preset::ALL, Preset::from_name);

    let mut suite = Suite::from_env("prombenchy/storage-microbench").with_alloc(&ALLOC);
    if let Some(l) = single_layout {
        suite = suite.with_tag("layout", l.name());
    }

    for &profile in &profiles {
        for &val_profile in &values {
            for &window in &windows {
                let ds = Dataset::generate(num_series, window, profile, val_profile);
                let total_samples = ds.total_samples;

                for &layout in &layouts {
                    let input = build_layout_input(&ds, layout);
                    let suffix = if single_layout.is_some() {
                        String::new()
                    } else {
                        format!("/layout={}", layout.name())
                    };

                    // 1. Write latency, allocations, bytes/sample, and total file bytes.
                    for &preset in &presets {
                        let bench_name = format!(
                            "Write/profile={}/values={}/window={}/preset={}{suffix}",
                            profile.name(),
                            val_profile.name(),
                            window.name(),
                            preset.name()
                        );
                        let rt_ref = &rt;
                        let sess_ref = &session;
                        let input_clone = input.clone();
                        suite = suite.bench(bench_name, move |b| {
                            b.report_allocs();
                            let mut last_bytes = 0usize;
                            b.reset_timer();
                            while b.keep_running() {
                                let (written, _) =
                                    rt_ref.block_on(write_layout(sess_ref, &input_clone, preset));
                                last_bytes = written.total_bytes();
                                black_box(written);
                            }
                            b.report_metric(
                                last_bytes as f64 / total_samples as f64,
                                "bytes/sample",
                            );
                            b.report_metric(last_bytes as f64, "file-bytes/op");
                        });
                    }

                    // 1b. End-to-end encode + write latency & allocations from raw Rust series data
                    // (isolates Arrow RecordBatch + Variant shredding vs direct Vortex-native build).
                    for &preset in &presets {
                        if preset != Preset::Default {
                            continue;
                        }
                        let bench_name = format!(
                            "EncodeWrite/profile={}/values={}/window={}/preset={}{suffix}",
                            profile.name(),
                            val_profile.name(),
                            window.name(),
                            preset.name()
                        );
                        let rt_ref = &rt;
                        let sess_ref = &session;
                        let ds_clone = ds.clone();
                        suite = suite.bench(bench_name, move |b| {
                            b.report_allocs();
                            let mut last_bytes = 0usize;
                            b.reset_timer();
                            while b.keep_running() {
                                let built = build_layout_input(&ds_clone, layout);
                                let (written, _) =
                                    rt_ref.block_on(write_layout(sess_ref, &built, preset));
                                last_bytes = written.total_bytes();
                                black_box(written);
                            }
                            b.report_metric(
                                last_bytes as f64 / total_samples as f64,
                                "bytes/sample",
                            );
                        });
                    }

                    // 2. Scan with predicate & projection pushdown -> canonical promql-rs batches.
                    let scan_presets: Vec<Preset> = match window {
                        Window::L1_2h => presets.clone(),
                        _ => presets
                            .iter()
                            .copied()
                            .filter(|&p| p == Preset::Default)
                            .collect(),
                    };
                    for preset in scan_presets {
                        let (written, _) = rt.block_on(write_layout(&session, &input, preset));
                        for query in QueryKind::ALL {
                            let (_exp_s, exp_p) = expected_query_counts(&ds, query);
                            let bench_name = format!(
                                "ScanToPromql/profile={}/values={}/window={}/preset={}/query={}{suffix}",
                                profile.name(),
                                val_profile.name(),
                                window.name(),
                                preset.name(),
                                query.name()
                            );
                            let rt_ref = &rt;
                            let sess_ref = &session;
                            let written_clone = written.clone();
                            let start_ms = ds.start_ms;
                            let end_ms = ds.end_ms + 1;
                            suite = suite.bench(bench_name, move |b| {
                                b.report_allocs();
                                b.reset_timer();
                                while b.keep_running() {
                                    let (batches, chunks, samples) =
                                        rt_ref.block_on(scan_to_promql(
                                            sess_ref,
                                            &written_clone,
                                            layout,
                                            query,
                                            start_ms,
                                            end_ms,
                                        ));
                                    debug_assert_eq!(samples, exp_p);
                                    black_box((batches, chunks, samples));
                                }
                            });
                        }
                    }
                }
            }

            // 3. L0->L1 schema unification + merge across 4 disjoint-label shards (l0_5m).
            let unify_ds = Dataset::generate(num_series, Window::L0_5m, profile, val_profile);
            let shard_datasets = unify_ds.split_disjoint_shards(4);
            let unified_shred_keys =
                unify_ds.promoted_labels_by_frequency(SHRED_PROMOTION_THRESHOLD);

            for &layout in &layouts {
                let suffix = if single_layout.is_some() {
                    String::new()
                } else {
                    format!("/layout={}", layout.name())
                };
                for &preset in &presets {
                    if preset != Preset::Compact && preset != Preset::Default {
                        continue;
                    }
                    let mut written_shards = Vec::with_capacity(shard_datasets.len());
                    for sds in &shard_datasets {
                        let input = build_layout_input(sds, layout);
                        let (w, _) = rt.block_on(write_layout(&session, &input, preset));
                        written_shards.push(w);
                    }
                    let bench_name = format!(
                        "UnifyMergeL0/profile={}/values={}/preset={}{suffix}",
                        profile.name(),
                        val_profile.name(),
                        preset.name()
                    );
                    let rt_ref = &rt;
                    let sess_ref = &session;
                    let shards_clone = written_shards;
                    let keys_clone = unified_shred_keys.clone();
                    let total_samples = unify_ds.total_samples;
                    suite = suite.bench(bench_name, move |b| {
                        b.report_allocs();
                        let mut last_bytes = 0usize;
                        b.reset_timer();
                        while b.keep_running() {
                            last_bytes = rt_ref.block_on(unify_merge_l0_shards(
                                sess_ref,
                                layout,
                                &shards_clone,
                                preset,
                                &keys_clone,
                            ));
                            black_box(last_bytes);
                        }
                        b.report_metric(last_bytes as f64 / total_samples as f64, "bytes/sample");
                    });
                }
            }
            // 4. Time-range pruning on a 2h partition with ephemeral series churn (8 x 15m slots,
            // querying the middle 15m slice = 12.5% selectivity). Measures top-level `min_ts`/`max_ts`
            // zone-map pruning vs decoding `samples` to filter timestamps.
            if windows.contains(&Window::L1_2h) {
                let base_2h = Dataset::generate(num_series, Window::L1_2h, profile, val_profile);
                let (churn_ds, q_start, q_end) = base_2h.with_ephemeral_churn(8);
                let (_exp_s, exp_p) = expected_time_range_counts(&churn_ds, q_start, q_end);
                for &layout in &layouts {
                    let suffix = if single_layout.is_some() {
                        String::new()
                    } else {
                        format!("/layout={}", layout.name())
                    };
                    let input = build_layout_input(&churn_ds, layout);
                    for &preset in &presets {
                        let (written, _) = rt.block_on(write_layout(&session, &input, preset));
                        let bench_name = format!(
                            "TimeRangePrune/profile={}/values={}/preset={}{suffix}",
                            profile.name(),
                            val_profile.name(),
                            preset.name()
                        );
                        let rt_ref = &rt;
                        let sess_ref = &session;
                        let written_clone = written.clone();
                        let start_ms = churn_ds.start_ms;
                        let end_ms = churn_ds.end_ms + 1;
                        suite = suite.bench(bench_name, move |b| {
                            b.report_allocs();
                            b.reset_timer();
                            while b.keep_running() {
                                let (batches, chunks, samples) =
                                    rt_ref.block_on(scan_time_range_to_promql(
                                        sess_ref,
                                        &written_clone,
                                        layout,
                                        q_start,
                                        q_end,
                                        start_ms,
                                        end_ms,
                                    ));
                                debug_assert_eq!(samples, exp_p);
                                black_box((batches, chunks, samples));
                            }
                        });
                    }
                }
            }
        }
    }

    suite.run();
}
