use xxhash_rust::xxh3::xxh3_64;

/// Prometheus staleness NaN bit pattern (`0x7ff0_0000_0000_0002`).
pub const STALE_NAN_BITS: u64 = 0x7ff0_0000_0000_0002;
/// Prometheus staleness marker as an `f64`.
pub const STALE_NAN: f64 = f64::from_bits(STALE_NAN_BITS);

/// Hot routing labels present on every series across all label profiles.
pub const HOT_LABELS: [&str; 5] = ["cluster", "namespace", "job", "instance", "pod"];

/// Metric-specific sparse labels used in the `normal` (27-label) profile.
pub const NORMAL_EXTRA_LABELS: [&str; 22] = [
    "method",
    "code",
    "route",
    "handler",
    "client",
    "service",
    "version",
    "env",
    "node",
    "cpu",
    "mode",
    "region",
    "zone",
    "device",
    "mountpoint",
    "container",
    "phase",
    "reason",
    "uid",
    "deployment",
    "queue",
    "shard",
];

/// Time-window / partition sizes matching real L0 flushes and L1 compacted partitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// Fresh ~10s-15s L0 flush: 1 sample per series.
    L0_1s,
    /// 1-minute L0 flush at 15s scrape interval: 4 samples per series.
    L0_1m,
    /// 5-minute L0 flush at 15s scrape interval: 20 samples per series.
    L0_5m,
    /// 2-hour compacted L1 partition at 15s scrape interval: 480 samples per series.
    L1_2h,
}

impl Window {
    pub const ALL: [Window; 4] = [Window::L0_1s, Window::L0_1m, Window::L0_5m, Window::L1_2h];

    pub fn name(self) -> &'static str {
        match self {
            Window::L0_1s => "l0_1s",
            Window::L0_1m => "l0_1m",
            Window::L0_5m => "l0_5m",
            Window::L1_2h => "l1_2h",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|w| w.name() == s)
    }

    pub fn samples_per_series(self) -> usize {
        match self {
            Window::L0_1s => 1,
            Window::L0_1m => 4,
            Window::L0_5m => 20,
            Window::L1_2h => 480,
        }
    }
}

/// Label-space density profile to test wide-schema column explosion and shredding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelProfile {
    /// 4 metric families, 5 hot + 22 metric-specific = 27 total label keys (~60% null per column).
    Normal,
    /// 20 metric families, 5 hot + 195 metric-specific = 200 total label keys (~95% null per column).
    Wide200,
}

impl LabelProfile {
    pub const ALL: [LabelProfile; 2] = [LabelProfile::Normal, LabelProfile::Wide200];

    pub fn name(self) -> &'static str {
        match self {
            LabelProfile::Normal => "normal27",
            LabelProfile::Wide200 => "wide200",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == s)
    }
}

/// Sample value distribution profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueProfile {
    /// Realistic mix: 40% int counters, 25% decimal counters, 20% noisy f64 gauges, 15% constant/step.
    Mixed,
    /// Counter-heavy Prometheus workload (int + 2-decimal counters + constant gauges).
    Counters,
}

impl ValueProfile {
    pub const ALL: [ValueProfile; 2] = [ValueProfile::Mixed, ValueProfile::Counters];

    pub fn name(self) -> &'static str {
        match self {
            ValueProfile::Mixed => "mixed",
            ValueProfile::Counters => "counters",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == s)
    }
}

/// Deterministic splitmix64 PRNG so fixtures are reproducible with zero extra dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn range_u64(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
    fn f64_unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

#[derive(Debug, Clone)]
pub struct SeriesData {
    pub name: String,
    pub hot: [String; 5],
    /// Sparse metric-specific labels indexed into `Dataset::extra_label_names`, sorted by index.
    pub extra: Vec<(usize, String)>,
    pub series_id: u64,
    pub timestamps: Vec<i64>,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct Dataset {
    pub extra_label_names: Vec<String>,
    pub series: Vec<SeriesData>,
    pub total_samples: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub label_profile: LabelProfile,
    pub value_profile: ValueProfile,
}

impl Dataset {
    /// Returns all label names (`HOT_LABELS` followed by `extra_label_names`).
    pub fn all_label_names(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(HOT_LABELS.len() + self.extra_label_names.len());
        for h in HOT_LABELS {
            out.push(h.to_string());
        }
        out.extend(self.extra_label_names.iter().cloned());
        out
    }

    /// Computes label names appearing in at least `min_row_fraction` of series (e.g., `0.05` = 5%),
    /// sorted alphabetically. Always excludes `__name__` since `__name__` is a top-level column.
    pub fn promoted_labels_by_frequency(&self, min_row_fraction: f64) -> Vec<String> {
        let total = self.series.len().max(1);
        let threshold = ((total as f64) * min_row_fraction).ceil() as usize;

        let mut out: Vec<String> = HOT_LABELS.iter().map(|s| (*s).to_string()).collect();
        let mut counts = vec![0usize; self.extra_label_names.len()];
        for s in &self.series {
            for (idx, _) in &s.extra {
                counts[*idx] += 1;
            }
        }
        for (idx, &cnt) in counts.iter().enumerate() {
            if cnt >= threshold {
                out.push(self.extra_label_names[idx].clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Generates a deterministic multi-metric Prometheus dataset sorted canonically by
    /// `(__name__, cluster, namespace, job, series_id, timestamp_ms)`.
    pub fn generate(
        num_series: usize,
        window: Window,
        label_profile: LabelProfile,
        value_profile: ValueProfile,
    ) -> Self {
        let samples_per_series = window.samples_per_series();
        let mut rng = Rng::new(0x5052_4f4d_5f56_5458);
        let base_ts: i64 = 1_760_000_000_000;
        let step_ms: i64 = 15_000;

        let extra_label_names: Vec<String> = match label_profile {
            LabelProfile::Normal => NORMAL_EXTRA_LABELS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            LabelProfile::Wide200 => {
                // Keep first 5 labels for http_requests_total ("method", "code", "route",
                // "handler", "client") and generate 190 sparse labels across 19 other metrics.
                let mut v: Vec<String> = NORMAL_EXTRA_LABELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
                for i in v.len()..195 {
                    v.push(format!("ext_lbl_{i:03}"));
                }
                v
            }
        };

        let clusters = ["prod-us-east1", "prod-eu-west1"];
        let methods = ["GET", "POST", "PUT", "DELETE"];
        let codes = ["200", "201", "400", "404", "500"];
        let routes = [
            "/api/v1/query",
            "/api/v1/query_range",
            "/api/v1/series",
            "/api/v1/write",
            "/healthz",
        ];
        let handlers = ["promql", "ingest", "metadata", "admin"];
        let clients = ["grafana", "alertmanager", "ruler", "cli"];
        let modes = ["user", "system", "idle", "iowait", "irq"];
        let regions = ["us-east1", "us-west1", "eu-west1"];
        let zones = ["a", "b", "c"];
        let phases = ["Running", "Pending", "Succeeded"];
        let reasons = ["Ready", "ContainersReady", "Scheduled"];

        let num_metrics = match label_profile {
            LabelProfile::Normal => 4,
            LabelProfile::Wide200 => 20,
        };
        let per_metric = (num_series / num_metrics).max(1);
        let mut series = Vec::with_capacity(num_series);

        for idx in 0..num_series {
            let metric_idx = (idx / per_metric).min(num_metrics - 1);
            let local = idx % per_metric;

            let cluster = clusters[local % clusters.len()].to_string();
            let namespace = format!("ns-{}", local % 10);
            let job = format!("job-{}", local % 8);
            let instance = format!("10.0.{}.{}:9090", (local / 50) % 255, local % 50);
            let pod = format!("app-{}-{:03}", local % 8, local % 200);
            let hot = [cluster, namespace, job, instance, pod];

            let (name, extra): (String, Vec<(usize, String)>) = match metric_idx {
                0 => {
                    let mut ex = vec![
                        (0, methods[local % methods.len()].to_string()),
                        (1, codes[(local / 4) % codes.len()].to_string()),
                        (2, routes[(local / 20) % routes.len()].to_string()),
                        (4, clients[(local / 3) % clients.len()].to_string()),
                    ];
                    // In Wide200, omit `handler` on half of `http_requests_total` series so its
                    // overall row frequency is 2.5% (< 5% shredding threshold), testing unshredded
                    // rare-label filtering alongside shredded hot/medium labels.
                    if label_profile == LabelProfile::Normal || local.is_multiple_of(2) {
                        ex.push((3, handlers[local % handlers.len()].to_string()));
                    }
                    ex.sort_unstable_by_key(|(k, _)| *k);
                    ("http_requests_total".to_string(), ex)
                }
                1 => (
                    "http_request_duration_seconds_sum".to_string(),
                    vec![
                        (0, methods[local % methods.len()].to_string()),
                        (1, codes[(local / 4) % codes.len()].to_string()),
                        (2, routes[(local / 20) % routes.len()].to_string()),
                        (5, format!("svc-{}", local % 12)),
                        (6, format!("v1.{}.0", local % 6)),
                        (7, "prod".to_string()),
                    ],
                ),
                2 => (
                    "node_cpu_utilization_ratio".to_string(),
                    vec![
                        (8, format!("gke-node-{:03}", local % 64)),
                        (9, format!("{}", local % 16)),
                        (10, modes[local % modes.len()].to_string()),
                        (11, regions[local % regions.len()].to_string()),
                        (12, zones[local % zones.len()].to_string()),
                        (13, format!("/dev/nvme0n{}", local % 4)),
                        (14, "/var/lib/kubelet".to_string()),
                    ],
                ),
                3 => (
                    "kube_pod_status_ready".to_string(),
                    vec![
                        (15, format!("container-{}", local % 6)),
                        (16, phases[local % phases.len()].to_string()),
                        (17, reasons[local % reasons.len()].to_string()),
                        (18, format!("uid-{:08x}", rng.next_u64() as u32)),
                        (19, format!("deploy-{}", local % 20)),
                        (20, format!("q-{}", local % 8)),
                        (21, format!("shard-{}", local % 16)),
                    ],
                ),
                m => {
                    // Sparse metric families in Wide200: each gets ~10 unique label keys
                    // (present in 5% of rows overall, or <5% when split across sub-variants).
                    let base_k = 22 + ((m - 4) * 10);
                    let mut ex = Vec::with_capacity(8);
                    for j in 0..8 {
                        let kidx = (base_k + j).min(extra_label_names.len() - 1);
                        // Make half the sparse keys appear in only 40% of this metric's series
                        // (~2% of total rows) so they stay below the 5% shredding threshold!
                        if j >= 4 && (local % 5) >= 2 {
                            continue;
                        }
                        ex.push((kidx, format!("val-{m}-{j}-{}", local % 16)));
                    }
                    ex.sort_unstable_by_key(|(k, _)| *k);
                    ex.dedup_by_key(|(k, _)| *k);
                    (format!("app_subsystem_{m:02}_total"), ex)
                }
            };

            // Compute canonical sorted XXH3-64 series_id.
            let mut pairs: Vec<(&str, &str)> = Vec::with_capacity(1 + 5 + extra.len());
            pairs.push(("__name__", name.as_str()));
            for (k, v) in HOT_LABELS.iter().zip(hot.iter()) {
                pairs.push((*k, v.as_str()));
            }
            for (kidx, v) in &extra {
                pairs.push((extra_label_names[*kidx].as_str(), v.as_str()));
            }
            pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
            let mut hash_buf = Vec::with_capacity(256);
            for (k, v) in &pairs {
                hash_buf.extend_from_slice(k.as_bytes());
                hash_buf.push(0xff);
                hash_buf.extend_from_slice(v.as_bytes());
                hash_buf.push(0xff);
            }
            let series_id = xxh3_64(&hash_buf);

            let mut timestamps = Vec::with_capacity(samples_per_series);
            let mut values = Vec::with_capacity(samples_per_series);
            let offset_ms = rng.range_u64(15_000) as i64;
            let mut counter_i: u64 = rng.range_u64(10_000);
            let mut counter_d: f64 = (rng.range_u64(5_000) as f64) * 0.01;
            let mut gauge_f: f64 = 0.15 + rng.f64_unit() * 0.70;
            let has_stale_tail = local % 100 == 99 && samples_per_series >= 4;
            let val_kind = metric_idx % 4;

            for s in 0..samples_per_series {
                let jitter = (rng.range_u64(101) as i64) - 50;
                let ts = base_ts + offset_ms + (s as i64) * step_ms + jitter;
                timestamps.push(ts);

                let val = if has_stale_tail && s == samples_per_series - 1 {
                    STALE_NAN
                } else {
                    match (value_profile, val_kind) {
                        (_, 0) => {
                            if s > 0 && s % 300 == 0 {
                                counter_i = 0;
                            }
                            counter_i += rng.range_u64(21);
                            counter_i as f64
                        }
                        (_, 1) => {
                            let inc = (rng.range_u64(250) as f64) * 0.0025;
                            counter_d = ((counter_d + inc) * 10_000.0).round() / 10_000.0;
                            counter_d
                        }
                        (ValueProfile::Mixed, 2) => {
                            let delta = (rng.f64_unit() - 0.5) * 0.01371928371;
                            gauge_f = (gauge_f + delta).clamp(0.0001, 0.9999);
                            gauge_f
                        }
                        (ValueProfile::Counters, 2) => {
                            counter_i += rng.range_u64(5);
                            counter_i as f64
                        }
                        _ => {
                            if rng.range_u64(200) == 0 {
                                0.0
                            } else {
                                1.0
                            }
                        }
                    }
                };
                values.push(val);
            }

            series.push(SeriesData {
                name,
                hot,
                extra,
                series_id,
                timestamps,
                values,
            });
        }

        // Canonical sort: (__name__, cluster, namespace, job, series_id).
        series.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.hot[0].cmp(&b.hot[0]))
                .then_with(|| a.hot[1].cmp(&b.hot[1]))
                .then_with(|| a.hot[2].cmp(&b.hot[2]))
                .then_with(|| a.series_id.cmp(&b.series_id))
        });

        let start_ms = series
            .iter()
            .filter_map(|s| s.timestamps.first().copied())
            .min()
            .unwrap_or(base_ts);
        let end_ms = series
            .iter()
            .filter_map(|s| s.timestamps.last().copied())
            .max()
            .unwrap_or(base_ts);
        let total_samples = series.iter().map(|s| s.timestamps.len()).sum();

        Self {
            extra_label_names,
            series,
            total_samples,
            start_ms,
            end_ms,
            label_profile,
            value_profile,
        }
    }

    /// Splits the dataset into `num_shards` disjoint metric-family shards, simulating L0 files
    /// written by different ingesters with different active label subsets for schema-unification benchmarks.
    pub fn split_disjoint_shards(&self, num_shards: usize) -> Vec<Dataset> {
        let mut buckets: Vec<Vec<SeriesData>> = vec![Vec::new(); num_shards];
        for s in &self.series {
            let h = xxh3_64(s.name.as_bytes()) as usize % num_shards;
            buckets[h].push(s.clone());
        }
        buckets
            .into_iter()
            .filter(|b| !b.is_empty())
            .map(|series| {
                // Keep only extra label names actually present in this shard so wide-schema
                // unification has to align disjoint schemas across L0 files.
                let mut used = vec![false; self.extra_label_names.len()];
                for s in &series {
                    for (kidx, _) in &s.extra {
                        used[*kidx] = true;
                    }
                }
                let mut remap = vec![usize::MAX; self.extra_label_names.len()];
                let mut local_names = Vec::new();
                for (i, &u) in used.iter().enumerate() {
                    if u {
                        remap[i] = local_names.len();
                        local_names.push(self.extra_label_names[i].clone());
                    }
                }
                let remapped_series: Vec<SeriesData> = series
                    .into_iter()
                    .map(|mut s| {
                        s.extra = s.extra.into_iter().map(|(k, v)| (remap[k], v)).collect();
                        s
                    })
                    .collect();
                let total_samples = remapped_series.iter().map(|s| s.timestamps.len()).sum();
                let start_ms = remapped_series
                    .iter()
                    .filter_map(|s| s.timestamps.first().copied())
                    .min()
                    .unwrap_or(self.start_ms);
                let end_ms = remapped_series
                    .iter()
                    .filter_map(|s| s.timestamps.last().copied())
                    .max()
                    .unwrap_or(self.end_ms);
                Dataset {
                    extra_label_names: local_names,
                    series: remapped_series,
                    total_samples,
                    start_ms,
                    end_ms,
                    label_profile: self.label_profile,
                    value_profile: self.value_profile,
                }
            })
            .collect()
    }

    /// Simulates ephemeral Kubernetes pod/series churn within a multi-hour partition by assigning
    /// each series to one of `num_slots` disjoint time slices (e.g. 8 x 15m slices inside a 2h
    /// partition). Returns the churned dataset plus the exact `[q_start, q_end]` bounds of the
    /// middle slice so every layout returns identical `(series, samples)` counts for time-range
    /// pruning benchmarks.
    pub fn with_ephemeral_churn(&self, num_slots: usize) -> (Dataset, i64, i64) {
        let slots = num_slots.max(1);
        let target_slot = slots / 2;
        let mut q_start = i64::MAX;
        let mut q_end = i64::MIN;

        let series: Vec<SeriesData> = self
            .series
            .iter()
            .enumerate()
            .map(|(idx, s)| {
                let n = s.timestamps.len();
                if n < slots {
                    return s.clone();
                }
                let slot = idx % slots;
                let slot_len = (n / slots).max(1);
                let start = (slot * slot_len).min(n - 1);
                let end = ((slot + 1) * slot_len).min(n).max(start + 1);
                let ts = s.timestamps[start..end].to_vec();
                if slot == target_slot {
                    q_start = q_start.min(*ts.first().unwrap());
                    q_end = q_end.max(*ts.last().unwrap());
                }
                SeriesData {
                    name: s.name.clone(),
                    hot: s.hot.clone(),
                    extra: s.extra.clone(),
                    series_id: s.series_id,
                    timestamps: ts,
                    values: s.values[start..end].to_vec(),
                }
            })
            .collect();
        let total_samples = series.iter().map(|s| s.timestamps.len()).sum();
        let start_ms = series
            .iter()
            .filter_map(|s| s.timestamps.first().copied())
            .min()
            .unwrap_or(self.start_ms);
        let end_ms = series
            .iter()
            .filter_map(|s| s.timestamps.last().copied())
            .max()
            .unwrap_or(self.end_ms);
        if q_start == i64::MAX {
            q_start = start_ms;
            q_end = end_ms;
        }
        (
            Dataset {
                extra_label_names: self.extra_label_names.clone(),
                series,
                total_samples,
                start_ms,
                end_ms,
                label_profile: self.label_profile,
                value_profile: self.value_profile,
            },
            q_start,
            q_end,
        )
    }
}
