use prombenchy_storage_microbench::dataset::{
    Dataset, LabelProfile, STALE_NAN_BITS, ValueProfile, Window,
};
use prombenchy_storage_microbench::layouts::{
    Layout, SHRED_PROMOTION_THRESHOLD, build_layout_input,
};
use prombenchy_storage_microbench::promql_scan::{
    QueryKind, expected_query_counts, scan_to_promql,
};
use prombenchy_storage_microbench::vortex_io::{Preset, verify_stale_nan, write_layout};
use vortex::VortexSessionDefault;
use vortex::session::VortexSession;

fn parse_env_list<T: Copy>(var: &str, all: &[T], parse: fn(&str) -> Option<T>) -> Vec<T> {
    match std::env::var(var) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(|s| parse(s.trim()).unwrap_or_else(|| panic!("unknown {var} entry: {}", s.trim())))
            .collect(),
        _ => all.to_vec(),
    }
}

#[tokio::main]
async fn main() {
    let session = VortexSession::default();
    let num_series: usize = std::env::var("SERIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2_000);
    let windows = parse_env_list("WINDOWS", &Window::ALL, Window::from_name);
    let profiles = parse_env_list("PROFILES", &LabelProfile::ALL, LabelProfile::from_name);
    let values = parse_env_list("VALUES", &[ValueProfile::Mixed], ValueProfile::from_name);
    let presets = parse_env_list("PRESETS", &Preset::ALL, Preset::from_name);
    let layouts = parse_env_list("LAYOUTS", &Layout::ALL, Layout::from_name);
    let verify_queries = std::env::var("VERIFY_QUERIES").ok().as_deref() != Some("0");

    println!("=== STALE_NAN (0x{STALE_NAN_BITS:016x}) bit-preservation check ===");
    for preset in &presets {
        for (label, ok, got_bits) in verify_stale_nan(&session, *preset).await {
            println!(
                "  {label:<28} ok={ok:<5} got_bits=0x{got_bits:016x} expected=0x{STALE_NAN_BITS:016x}"
            );
        }
    }

    for &profile in &profiles {
        for &val_profile in &values {
            for &window in &windows {
                let ds = Dataset::generate(num_series, window, profile, val_profile);
                let promoted = ds.promoted_labels_by_frequency(SHRED_PROMOTION_THRESHOLD);
                println!(
                    "\n=== profile={} values={} window={} ({} series x {} samples = {} total; {} label keys, {} shredded >=5%) ===",
                    profile.name(),
                    val_profile.name(),
                    window.name(),
                    ds.series.len(),
                    window.samples_per_series(),
                    ds.total_samples,
                    ds.all_label_names().len(),
                    promoted.len(),
                );
                for &preset in &presets {
                    println!("  -- preset={} --", preset.name());
                    for &layout in &layouts {
                        let input = build_layout_input(&ds, layout);
                        let (written, col_sizes) = write_layout(&session, &input, preset).await;
                        let total_bytes = written.total_bytes();
                        let bps = total_bytes as f64 / ds.total_samples as f64;
                        let sum_cols: u64 = col_sizes.iter().map(|(_, s)| *s).sum();
                        let overhead = total_bytes as i64 - sum_cols as i64;
                        let lbl_bytes: u64 = col_sizes
                            .iter()
                            .filter(|(n, _)| {
                                n.contains("lbl_")
                                    || n.contains("__name__")
                                    || n.contains("series_")
                                    || n.contains("labels")
                                    || n.contains("otap.metrics")
                                    || n.contains("otap.res_attrs")
                                    || n.contains("otap.dp_attrs")
                            })
                            .map(|(_, s)| *s)
                            .sum();
                        let sample_bytes: u64 = col_sizes
                            .iter()
                            .filter(|(n, _)| {
                                n.contains("timestamp")
                                    || n.contains("value")
                                    || n.contains("samples")
                                    || n.contains("min_ts")
                                    || n.contains("max_ts")
                                    || n.contains("otap.dp.")
                            })
                            .map(|(_, s)| *s)
                            .sum();

                        if verify_queries && preset == Preset::Default {
                            for q in QueryKind::ALL {
                                let (exp_s, exp_p) = expected_query_counts(&ds, q);
                                let (_b, _c, got_p) = scan_to_promql(
                                    &session,
                                    &written,
                                    layout,
                                    q,
                                    ds.start_ms,
                                    ds.end_ms + 1,
                                )
                                .await;
                                assert_eq!(
                                    got_p,
                                    exp_p,
                                    "mismatch profile={} window={} layout={} query={} (exp_series={exp_s})",
                                    profile.name(),
                                    window.name(),
                                    layout.name(),
                                    q.name()
                                );
                            }
                        }

                        println!(
                            "    {:<24} total={:>9} B ({:>6.3} B/sample)  sample_cols={:>8} B  lbl+id_cols={:>8} B  footer/meta={:>7} B",
                            layout.name(),
                            total_bytes,
                            bps,
                            sample_bytes,
                            lbl_bytes,
                            overhead
                        );
                    }
                }
            }
        }
    }
}
