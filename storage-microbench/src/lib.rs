pub mod dataset;
pub mod layouts;
pub mod promql_scan;
pub mod unify;
pub mod vortex_io;

#[cfg(test)]
mod tests {
    use vortex::VortexSessionDefault;
    use vortex::session::VortexSession;

    use crate::dataset::{Dataset, LabelProfile, ValueProfile, Window};
    use crate::layouts::{Layout, SHRED_PROMOTION_THRESHOLD, build_layout_input};
    use crate::promql_scan::{QueryKind, expected_query_counts, scan_to_promql};
    use crate::unify::unify_merge_l0_shards;
    use crate::vortex_io::{Preset, verify_stale_nan, write_layout};

    #[tokio::test]
    async fn stale_nan_bit_preservation() {
        let session = VortexSession::default();
        for preset in Preset::ALL {
            for (label, ok, got_bits) in verify_stale_nan(&session, preset).await {
                assert!(ok, "STALE_NAN corrupted for {label}: got 0x{got_bits:016x}");
            }
        }
    }

    #[tokio::test]
    async fn all_layouts_roundtrip_and_query_match_normal_and_wide200() {
        let session = VortexSession::default();
        for profile in LabelProfile::ALL {
            for window in [Window::L0_1s, Window::L0_5m] {
                let ds = Dataset::generate(200, window, profile, ValueProfile::Mixed);
                for layout in Layout::ALL {
                    let input = build_layout_input(&ds, layout);
                    let (written, _) = write_layout(&session, &input, Preset::Default).await;
                    for query in QueryKind::ALL {
                        let (exp_s, exp_p) = expected_query_counts(&ds, query);
                        let (_batches, _chunks, got_p) = scan_to_promql(
                            &session,
                            &written,
                            layout,
                            query,
                            ds.start_ms,
                            ds.end_ms + 1,
                        )
                        .await;
                        assert_eq!(
                            got_p,
                            exp_p,
                            "sample mismatch profile={} window={} layout={} query={} (exp_series={exp_s})",
                            profile.name(),
                            window.name(),
                            layout.name(),
                            query.name()
                        );
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn unify_merge_disjoint_l0_shards_succeeds_for_all_layouts() {
        let session = VortexSession::default();
        let ds = Dataset::generate(
            200,
            Window::L0_1m,
            LabelProfile::Wide200,
            ValueProfile::Mixed,
        );
        let shards_ds = ds.split_disjoint_shards(4);
        let unified_keys = ds.promoted_labels_by_frequency(SHRED_PROMOTION_THRESHOLD);

        for layout in Layout::ALL {
            let mut written_shards = Vec::with_capacity(shards_ds.len());
            for sds in &shards_ds {
                let input = build_layout_input(sds, layout);
                let (w, _) = write_layout(&session, &input, Preset::Default).await;
                written_shards.push(w);
            }
            let merged_bytes = unify_merge_l0_shards(
                &session,
                layout,
                &written_shards,
                Preset::Default,
                &unified_keys,
            )
            .await;
            assert!(
                merged_bytes > 0,
                "empty merged output for {}",
                layout.name()
            );
        }
    }
}
