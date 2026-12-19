use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::{
    Float64Builder, MapBuilder, MapFieldNames, NullBuilder, StringBuilder, StringViewBuilder,
    TimestampMillisecondBuilder, TimestampNanosecondBuilder, UInt8Builder, UInt16Builder,
    UInt32Builder, UInt64Builder,
};
use arrow_array::{
    ArrayRef, Float64Array, ListArray, RecordBatch, StructArray, TimestampMillisecondArray,
};
use arrow_buffer::{OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, Fields, Schema, TimeUnit};
use parquet_variant::{VariantBuilder, VariantBuilderExt};
use parquet_variant_compute::{VariantArray, VariantArrayBuilder, shred_variant};
use vortex::VortexSessionDefault;
use vortex::array::arrays::{
    ListArray as VxListArray, PrimitiveArray as VxPrimitiveArray, StructArray as VxStructArray,
};
use vortex::array::builders::{ArrayBuilder, VarBinViewBuilder as VxVarBinViewBuilder};
use vortex::array::validity::Validity as VxValidity;
use vortex::array::{ArrayRef as VxArrayRef, IntoArray, VortexSessionExecute};
use vortex::buffer::{Buffer as VxBuffer, BufferAllocatorRef};
use vortex::dtype::{DType, FieldNames, Nullability, PType, StructFields};
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::session::VortexSession;

use crate::dataset::{Dataset, HOT_LABELS, STALE_NAN_BITS};

/// Default Prometheus TSDB-like chunk size (120 samples = 30m at 15s scrape).
pub const TSDB_CHUNK_SAMPLES: usize = 120;

/// Default row-frequency threshold for Parquet Variant shredding (5% of rows).
pub const SHRED_PROMOTION_THRESHOLD: f64 = 0.05;

pub fn label_col_name(label: &str) -> String {
    format!("lbl_{label}")
}

pub fn ts_ms_type() -> DataType {
    DataType::Timestamp(arrow_schema::TimeUnit::Millisecond, None)
}

pub fn sample_struct_fields() -> Fields {
    Fields::from(vec![
        Field::new("timestamp", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
    ])
}

pub fn samples_list_field() -> Field {
    let item = Arc::new(Field::new(
        "item",
        DataType::Struct(sample_struct_fields()),
        false,
    ));
    Field::new("samples", DataType::List(item), false)
}

/// Nullable all-null placeholder for native histograms (verifies zero-byte elision for float series).
pub fn histogram_placeholder_field() -> Field {
    Field::new("histogram", DataType::Null, true)
}

pub fn extra_map_field() -> Field {
    let entries = Field::new(
        "entries",
        DataType::Struct(Fields::from(vec![
            Field::new("keys", DataType::Utf8, false),
            Field::new("values", DataType::Utf8, true),
        ])),
        false,
    );
    Field::new("lbl__extra", DataType::Map(Arc::new(entries), false), true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// 1 row = 1 sample; all labels as nullable `lbl_<k>` columns.
    SampleWide,
    /// 1 row = 1 sample; 5 hot `lbl_<k>` columns + `lbl__extra: Map<Utf8, Utf8>`.
    SampleHybrid,
    /// 1 row = 1 sample; `labels: ParquetVariant` shredded at >=5% row frequency.
    SampleShreddedVariant,
    /// 1 row = 1 chunk (<=120 samples); `samples: List<Struct<timestamp, value>>`, wide `lbl_<k>`.
    Chunk120Wide,
    /// 1 row = 1 chunk (<=120 samples); separate `timestamps: List<ts>` + `values: List<f64>`, wide `lbl_<k>`.
    Chunk120SplitWide,
    /// 1 row = 1 chunk (<=120 samples); `samples: List<Struct<timestamp, value>>`, 5 hot + `lbl__extra`.
    Chunk120Hybrid,
    /// 1 row = 1 full-partition series chunk (1 sample on L0_1s, 480 on L1_2h); wide `lbl_<k>`.
    Chunk2hWide,
    /// 1 row = 1 full-partition series chunk; 5 promoted hot `lbl_<k>` + `lbl__extra: Map<Utf8, Utf8>`.
    Chunk2hHybrid,
    /// 1 row = 1 full-partition series chunk; `labels: ParquetVariant` shredded dynamically at >=5% row frequency.
    Chunk2hShreddedVariant,
    /// 1 row = 1 full-partition series chunk; `labels: ParquetVariant` shredded on configured fixed hot labels only,
    /// with all other labels in the unshredded binary Variant `value` blob.
    Chunk2hHotVariant,
    /// 1 row = 1 full-partition series chunk; 4-column unshredded Variant schema (`__name__`, `series_id`,
    /// unshredded `labels: ParquetVariant`, `samples: List<Struct<timestamp, value>>`, no `min_ts`/`max_ts`)
    /// built via Arrow `RecordBatch`.
    Chunk2hUnshreddedVariant,
    /// Identical 4-column unshredded Variant schema (`__name__: Utf8`, `series_id: U64`, `labels: Variant`,
    /// `samples: List<Struct<timestamp: I64, value: F64>>`) built directly as native Vortex arrays without Arrow.
    Chunk2hUnshreddedVariantNative,
    /// Two files: `series` (1 row/series, wide labels) + `samples` (fixed 4-col sample table).
    TwoTable,
    /// Two files: `series` (1 row/series, 5 hot `lbl_<k>` + `lbl__extra: Map<Utf8, Utf8>`) + `samples` (fixed 4-col).
    TwoTableHybrid,
    /// Multi-table normalized OTAP (OpenTelemetry Arrow Protocol) metrics schema:
    /// `univariate_metrics`, `resource_attrs`, `number_data_points`, and `number_dp_attrs`.
    Otap,
}

impl Layout {
    pub const ALL: [Layout; 15] = [
        Layout::SampleWide,
        Layout::SampleHybrid,
        Layout::SampleShreddedVariant,
        Layout::Chunk120Wide,
        Layout::Chunk120SplitWide,
        Layout::Chunk120Hybrid,
        Layout::Chunk2hWide,
        Layout::Chunk2hHybrid,
        Layout::Chunk2hShreddedVariant,
        Layout::Chunk2hHotVariant,
        Layout::Chunk2hUnshreddedVariant,
        Layout::Chunk2hUnshreddedVariantNative,
        Layout::TwoTable,
        Layout::TwoTableHybrid,
        Layout::Otap,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Layout::SampleWide => "sample_wide",
            Layout::SampleHybrid => "sample_hybrid",
            Layout::SampleShreddedVariant => "sample_shredded_variant",
            Layout::Chunk120Wide => "chunk120_wide",
            Layout::Chunk120SplitWide => "chunk120_split_wide",
            Layout::Chunk120Hybrid => "chunk120_hybrid",
            Layout::Chunk2hWide => "chunk2h_wide",
            Layout::Chunk2hHybrid => "chunk2h_hybrid",
            Layout::Chunk2hShreddedVariant => "chunk2h_shredded_variant",
            Layout::Chunk2hHotVariant => "chunk2h_hot_variant",
            Layout::Chunk2hUnshreddedVariant => "chunk2h_unshredded_variant",
            Layout::Chunk2hUnshreddedVariantNative => "chunk2h_unshredded_variant_native",
            Layout::TwoTable => "two_table",
            Layout::TwoTableHybrid => "two_table_hybrid",
            Layout::Otap => "otap",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.name() == s)
    }
}

/// Built input arrays for a given layout (Arrow `RecordBatch`es or a native Vortex array).
#[derive(Clone)]
pub enum LayoutInput {
    Single(RecordBatch),
    VortexNative(VxArrayRef),
    TwoTable {
        series: RecordBatch,
        samples: RecordBatch,
    },
    Otap {
        univariate_metrics: RecordBatch,
        resource_attrs: RecordBatch,
        number_data_points: RecordBatch,
        number_dp_attrs: RecordBatch,
    },
}

pub fn build_layout_input(ds: &Dataset, layout: Layout) -> LayoutInput {
    match layout {
        Layout::SampleWide => LayoutInput::Single(build_sample_wide(ds)),
        Layout::SampleHybrid => LayoutInput::Single(build_sample_hybrid(ds)),
        Layout::SampleShreddedVariant => LayoutInput::Single(build_sample_shredded_variant(ds)),
        Layout::Chunk120Wide => LayoutInput::Single(build_chunk_wide(ds, Some(TSDB_CHUNK_SAMPLES))),
        Layout::Chunk120SplitWide => {
            LayoutInput::Single(build_chunk_split_wide(ds, Some(TSDB_CHUNK_SAMPLES)))
        }
        Layout::Chunk120Hybrid => {
            LayoutInput::Single(build_chunk_hybrid(ds, Some(TSDB_CHUNK_SAMPLES)))
        }
        Layout::Chunk2hWide => LayoutInput::Single(build_chunk_wide(ds, None)),
        Layout::Chunk2hHybrid => LayoutInput::Single(build_chunk_hybrid(ds, None)),
        Layout::Chunk2hShreddedVariant => {
            let promoted = ds.promoted_labels_by_frequency(SHRED_PROMOTION_THRESHOLD);
            LayoutInput::Single(build_chunk_shredded_variant(ds, None, &promoted))
        }
        Layout::Chunk2hHotVariant => {
            let mut promoted: Vec<String> = HOT_LABELS.iter().map(|s| (*s).to_string()).collect();
            promoted.sort();
            LayoutInput::Single(build_chunk_shredded_variant(ds, None, &promoted))
        }
        Layout::Chunk2hUnshreddedVariant => LayoutInput::Single(build_chunk_unshredded_variant(ds)),
        Layout::Chunk2hUnshreddedVariantNative => {
            LayoutInput::VortexNative(build_chunk_unshredded_variant_native(ds))
        }
        Layout::TwoTable => {
            let (series, samples) = build_two_table(ds);
            LayoutInput::TwoTable { series, samples }
        }
        Layout::TwoTableHybrid => {
            let (series, samples) = build_two_table_hybrid(ds);
            LayoutInput::TwoTable { series, samples }
        }
        Layout::Otap => {
            let (univariate_metrics, resource_attrs, number_data_points, number_dp_attrs) =
                build_otap(ds);
            LayoutInput::Otap {
                univariate_metrics,
                resource_attrs,
                number_data_points,
                number_dp_attrs,
            }
        }
    }
}

fn new_map_builder(capacity: usize) -> MapBuilder<StringBuilder, StringBuilder> {
    MapBuilder::with_capacity(
        Some(MapFieldNames {
            entry: "entries".to_string(),
            key: "keys".to_string(),
            value: "values".to_string(),
        }),
        StringBuilder::with_capacity(capacity * 5, capacity * 40),
        StringBuilder::with_capacity(capacity * 5, capacity * 60),
        capacity,
    )
}

fn append_map_row(
    mb: &mut MapBuilder<StringBuilder, StringBuilder>,
    extra_names: &[String],
    extra: &[(usize, String)],
) {
    if extra.is_empty() {
        mb.append(false).unwrap();
    } else {
        for (kidx, v) in extra {
            mb.keys().append_value(&extra_names[*kidx]);
            mb.values().append_value(v);
        }
        mb.append(true).unwrap();
    }
}

/// Builds a shredded `VariantArray` for label objects promoting `promoted_keys` into typed
/// `Utf8View` columns inside `typed_value`, while keeping all remaining keys in the compact
/// binary Variant `value` blob.
fn build_shredded_labels_variant(
    ds: &Dataset,
    row_repeats: impl Fn(usize) -> usize,
    total_rows: usize,
    promoted_keys: &[String],
) -> (Field, ArrayRef) {
    let mut vb = VariantArrayBuilder::new(total_rows);
    for (s_idx, s) in ds.series.iter().enumerate() {
        let reps = row_repeats(s_idx);
        for _ in 0..reps {
            let mut obj = vb.new_object();
            for (k, v) in HOT_LABELS.iter().zip(s.hot.iter()) {
                obj.insert(k, v.as_str());
            }
            for (kidx, v) in &s.extra {
                obj.insert(ds.extra_label_names[*kidx].as_str(), v.as_str());
            }
            obj.finish();
        }
    }
    let unshredded: VariantArray = vb.build();

    let shred_fields: Fields = promoted_keys
        .iter()
        .map(|k| Field::new(k, DataType::Utf8View, true))
        .collect();
    let shredded =
        shred_variant(&unshredded, &DataType::Struct(shred_fields)).expect("shred variant");

    // Ensure Arrow canonical extension metadata `ARROW:extension:name = "arrow.parquet.variant"`
    // is present on the Field so Vortex imports it as a native `vortex.parquet.variant` column.
    let mut field = shredded.field("labels");
    let mut meta: HashMap<String, String> = field.metadata().clone().into();
    meta.insert(
        "ARROW:extension:name".to_string(),
        "arrow.parquet.variant".to_string(),
    );
    meta.entry("ARROW:extension:metadata".to_string())
        .or_default();
    field = field.with_metadata(meta);

    (field, Arc::new(shredded.into_inner()))
}

fn build_sample_wide(ds: &Dataset) -> RecordBatch {
    let n = ds.total_samples;
    let extra_len = ds.extra_label_names.len();
    let mut fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("timestamp_ms", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
        histogram_placeholder_field(),
    ];
    for l in HOT_LABELS {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    for l in &ds.extra_label_names {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    let schema = Arc::new(Schema::new(fields));

    let mut name_b = StringViewBuilder::with_capacity(n);
    let mut sid_b = UInt64Builder::with_capacity(n);
    let mut ts_b = TimestampMillisecondBuilder::with_capacity(n);
    let mut val_b = Float64Builder::with_capacity(n);
    let mut hist_b = NullBuilder::new();
    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(n))
        .collect();
    let mut extra_b: Vec<StringViewBuilder> = (0..extra_len)
        .map(|_| StringViewBuilder::with_capacity(n))
        .collect();
    let mut extra_lookup: Vec<Option<&str>> = vec![None; extra_len];

    for s in &ds.series {
        extra_lookup.fill(None);
        for (kidx, v) in &s.extra {
            extra_lookup[*kidx] = Some(v.as_str());
        }
        let m = s.timestamps.len();
        hist_b.append_nulls(m);
        for i in 0..m {
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            ts_b.append_value(s.timestamps[i]);
            val_b.append_value(s.values[i]);
            for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
                b.append_value(val);
            }
            for e in 0..extra_len {
                match extra_lookup[e] {
                    Some(v) => extra_b[e].append_value(v),
                    None => extra_b[e].append_null(),
                }
            }
        }
    }

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(5 + HOT_LABELS.len() + extra_len);
    cols.push(Arc::new(name_b.finish()));
    cols.push(Arc::new(sid_b.finish()));
    cols.push(Arc::new(ts_b.finish()));
    cols.push(Arc::new(val_b.finish()));
    cols.push(Arc::new(hist_b.finish()));
    for mut b in hot_b {
        cols.push(Arc::new(b.finish()));
    }
    for mut b in extra_b {
        cols.push(Arc::new(b.finish()));
    }
    RecordBatch::try_new(schema, cols).unwrap()
}

fn build_sample_hybrid(ds: &Dataset) -> RecordBatch {
    let n = ds.total_samples;
    let mut fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("timestamp_ms", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
        histogram_placeholder_field(),
    ];
    for l in HOT_LABELS {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    fields.push(extra_map_field());
    let schema = Arc::new(Schema::new(fields));

    let mut name_b = StringViewBuilder::with_capacity(n);
    let mut sid_b = UInt64Builder::with_capacity(n);
    let mut ts_b = TimestampMillisecondBuilder::with_capacity(n);
    let mut val_b = Float64Builder::with_capacity(n);
    let mut hist_b = NullBuilder::new();
    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(n))
        .collect();
    let mut map_b = new_map_builder(n);

    for s in &ds.series {
        let m = s.timestamps.len();
        hist_b.append_nulls(m);
        for i in 0..m {
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            ts_b.append_value(s.timestamps[i]);
            val_b.append_value(s.values[i]);
            for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
                b.append_value(val);
            }
            append_map_row(&mut map_b, &ds.extra_label_names, &s.extra);
        }
    }

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(6 + HOT_LABELS.len());
    cols.push(Arc::new(name_b.finish()));
    cols.push(Arc::new(sid_b.finish()));
    cols.push(Arc::new(ts_b.finish()));
    cols.push(Arc::new(val_b.finish()));
    cols.push(Arc::new(hist_b.finish()));
    for mut b in hot_b {
        cols.push(Arc::new(b.finish()));
    }
    cols.push(Arc::new(map_b.finish()));
    RecordBatch::try_new(schema, cols).unwrap()
}

fn build_sample_shredded_variant(ds: &Dataset) -> RecordBatch {
    let n = ds.total_samples;
    let promoted = ds.promoted_labels_by_frequency(SHRED_PROMOTION_THRESHOLD);
    let (labels_field, labels_arr) =
        build_shredded_labels_variant(ds, |i| ds.series[i].timestamps.len(), n, &promoted);

    let schema = Arc::new(Schema::new(vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("timestamp_ms", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
        histogram_placeholder_field(),
        labels_field,
    ]));

    let mut name_b = StringViewBuilder::with_capacity(n);
    let mut sid_b = UInt64Builder::with_capacity(n);
    let mut ts_b = TimestampMillisecondBuilder::with_capacity(n);
    let mut val_b = Float64Builder::with_capacity(n);
    let mut hist_b = NullBuilder::new();

    for s in &ds.series {
        let m = s.timestamps.len();
        hist_b.append_nulls(m);
        for i in 0..m {
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            ts_b.append_value(s.timestamps[i]);
            val_b.append_value(s.values[i]);
        }
    }

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(name_b.finish()),
            Arc::new(sid_b.finish()),
            Arc::new(ts_b.finish()),
            Arc::new(val_b.finish()),
            Arc::new(hist_b.finish()),
            labels_arr,
        ],
    )
    .unwrap()
}

fn chunks_per_series(len: usize, max_chunk: Option<usize>) -> usize {
    match max_chunk {
        Some(c) => len.div_ceil(c),
        None => usize::from(len > 0),
    }
}

fn build_chunk_wide(ds: &Dataset, max_chunk: Option<usize>) -> RecordBatch {
    let total_chunks: usize = ds
        .series
        .iter()
        .map(|s| chunks_per_series(s.timestamps.len(), max_chunk))
        .sum();
    let extra_len = ds.extra_label_names.len();
    let mut fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
        samples_list_field(),
    ];
    for l in HOT_LABELS {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    for l in &ds.extra_label_names {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    let schema = Arc::new(Schema::new(fields));

    let mut name_b = StringViewBuilder::with_capacity(total_chunks);
    let mut sid_b = UInt64Builder::with_capacity(total_chunks);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut offsets: Vec<i32> = Vec::with_capacity(total_chunks + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);

    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(total_chunks))
        .collect();
    let mut extra_b: Vec<StringViewBuilder> = (0..extra_len)
        .map(|_| StringViewBuilder::with_capacity(total_chunks))
        .collect();
    let mut extra_lookup: Vec<Option<&str>> = vec![None; extra_len];

    for s in &ds.series {
        extra_lookup.fill(None);
        for (kidx, v) in &s.extra {
            extra_lookup[*kidx] = Some(v.as_str());
        }
        let step = max_chunk.unwrap_or(s.timestamps.len().max(1));
        let mut start = 0;
        while start < s.timestamps.len() {
            let end = (start + step).min(s.timestamps.len());
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            min_ts_b.append_value(s.timestamps[start]);
            max_ts_b.append_value(s.timestamps[end - 1]);
            flat_ts.extend_from_slice(&s.timestamps[start..end]);
            flat_val.extend_from_slice(&s.values[start..end]);
            offsets.push(flat_ts.len() as i32);
            for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
                b.append_value(val);
            }
            for e in 0..extra_len {
                match extra_lookup[e] {
                    Some(v) => extra_b[e].append_value(v),
                    None => extra_b[e].append_null(),
                }
            }
            start = end;
        }
    }

    let sample_struct = StructArray::try_new(
        sample_struct_fields(),
        vec![
            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
        ],
        None,
    )
    .unwrap();
    let samples_list = ListArray::try_new(
        Arc::new(Field::new(
            "item",
            DataType::Struct(sample_struct_fields()),
            false,
        )),
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        Arc::new(sample_struct),
        None,
    )
    .unwrap();

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(5 + HOT_LABELS.len() + extra_len);
    cols.push(Arc::new(name_b.finish()));
    cols.push(Arc::new(sid_b.finish()));
    cols.push(Arc::new(min_ts_b.finish()));
    cols.push(Arc::new(max_ts_b.finish()));
    cols.push(Arc::new(samples_list));
    for mut b in hot_b {
        cols.push(Arc::new(b.finish()));
    }
    for mut b in extra_b {
        cols.push(Arc::new(b.finish()));
    }
    RecordBatch::try_new(schema, cols).unwrap()
}

fn build_chunk_split_wide(ds: &Dataset, max_chunk: Option<usize>) -> RecordBatch {
    let total_chunks: usize = ds
        .series
        .iter()
        .map(|s| chunks_per_series(s.timestamps.len(), max_chunk))
        .sum();
    let extra_len = ds.extra_label_names.len();
    let ts_item = Arc::new(Field::new("item", ts_ms_type(), false));
    let val_item = Arc::new(Field::new("item", DataType::Float64, false));

    let mut fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
        Field::new("timestamps", DataType::List(Arc::clone(&ts_item)), false),
        Field::new("values", DataType::List(Arc::clone(&val_item)), false),
    ];
    for l in HOT_LABELS {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    for l in &ds.extra_label_names {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    let schema = Arc::new(Schema::new(fields));

    let mut name_b = StringViewBuilder::with_capacity(total_chunks);
    let mut sid_b = UInt64Builder::with_capacity(total_chunks);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut offsets: Vec<i32> = Vec::with_capacity(total_chunks + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);

    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(total_chunks))
        .collect();
    let mut extra_b: Vec<StringViewBuilder> = (0..extra_len)
        .map(|_| StringViewBuilder::with_capacity(total_chunks))
        .collect();
    let mut extra_lookup: Vec<Option<&str>> = vec![None; extra_len];

    for s in &ds.series {
        extra_lookup.fill(None);
        for (kidx, v) in &s.extra {
            extra_lookup[*kidx] = Some(v.as_str());
        }
        let step = max_chunk.unwrap_or(s.timestamps.len().max(1));
        let mut start = 0;
        while start < s.timestamps.len() {
            let end = (start + step).min(s.timestamps.len());
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            min_ts_b.append_value(s.timestamps[start]);
            max_ts_b.append_value(s.timestamps[end - 1]);
            flat_ts.extend_from_slice(&s.timestamps[start..end]);
            flat_val.extend_from_slice(&s.values[start..end]);
            offsets.push(flat_ts.len() as i32);
            for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
                b.append_value(val);
            }
            for e in 0..extra_len {
                match extra_lookup[e] {
                    Some(v) => extra_b[e].append_value(v),
                    None => extra_b[e].append_null(),
                }
            }
            start = end;
        }
    }

    let off = OffsetBuffer::new(ScalarBuffer::from(offsets));
    let ts_list = ListArray::try_new(
        ts_item,
        off.clone(),
        Arc::new(TimestampMillisecondArray::from(flat_ts)),
        None,
    )
    .unwrap();
    let val_list =
        ListArray::try_new(val_item, off, Arc::new(Float64Array::from(flat_val)), None).unwrap();

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(6 + HOT_LABELS.len() + extra_len);
    cols.push(Arc::new(name_b.finish()));
    cols.push(Arc::new(sid_b.finish()));
    cols.push(Arc::new(min_ts_b.finish()));
    cols.push(Arc::new(max_ts_b.finish()));
    cols.push(Arc::new(ts_list));
    cols.push(Arc::new(val_list));
    for mut b in hot_b {
        cols.push(Arc::new(b.finish()));
    }
    for mut b in extra_b {
        cols.push(Arc::new(b.finish()));
    }
    RecordBatch::try_new(schema, cols).unwrap()
}

fn build_chunk_hybrid(ds: &Dataset, max_chunk: Option<usize>) -> RecordBatch {
    let total_chunks: usize = ds
        .series
        .iter()
        .map(|s| chunks_per_series(s.timestamps.len(), max_chunk))
        .sum();
    let mut fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
        samples_list_field(),
    ];
    for l in HOT_LABELS {
        fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    fields.push(extra_map_field());
    let schema = Arc::new(Schema::new(fields));

    let mut name_b = StringViewBuilder::with_capacity(total_chunks);
    let mut sid_b = UInt64Builder::with_capacity(total_chunks);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut offsets: Vec<i32> = Vec::with_capacity(total_chunks + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);
    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(total_chunks))
        .collect();
    let mut map_b = new_map_builder(total_chunks);

    for s in &ds.series {
        let step = max_chunk.unwrap_or(s.timestamps.len().max(1));
        let mut start = 0;
        while start < s.timestamps.len() {
            let end = (start + step).min(s.timestamps.len());
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            min_ts_b.append_value(s.timestamps[start]);
            max_ts_b.append_value(s.timestamps[end - 1]);
            flat_ts.extend_from_slice(&s.timestamps[start..end]);
            flat_val.extend_from_slice(&s.values[start..end]);
            offsets.push(flat_ts.len() as i32);
            for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
                b.append_value(val);
            }
            append_map_row(&mut map_b, &ds.extra_label_names, &s.extra);
            start = end;
        }
    }

    let sample_struct = StructArray::try_new(
        sample_struct_fields(),
        vec![
            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
        ],
        None,
    )
    .unwrap();
    let samples_list = ListArray::try_new(
        Arc::new(Field::new(
            "item",
            DataType::Struct(sample_struct_fields()),
            false,
        )),
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        Arc::new(sample_struct),
        None,
    )
    .unwrap();

    let mut cols: Vec<ArrayRef> = Vec::with_capacity(6 + HOT_LABELS.len());
    cols.push(Arc::new(name_b.finish()));
    cols.push(Arc::new(sid_b.finish()));
    cols.push(Arc::new(min_ts_b.finish()));
    cols.push(Arc::new(max_ts_b.finish()));
    cols.push(Arc::new(samples_list));
    for mut b in hot_b {
        cols.push(Arc::new(b.finish()));
    }
    cols.push(Arc::new(map_b.finish()));
    RecordBatch::try_new(schema, cols).unwrap()
}

fn build_chunk_shredded_variant(
    ds: &Dataset,
    max_chunk: Option<usize>,
    promoted_keys: &[String],
) -> RecordBatch {
    let total_chunks: usize = ds
        .series
        .iter()
        .map(|s| chunks_per_series(s.timestamps.len(), max_chunk))
        .sum();
    let (labels_field, labels_arr) = build_shredded_labels_variant(
        ds,
        |i| chunks_per_series(ds.series[i].timestamps.len(), max_chunk),
        total_chunks,
        promoted_keys,
    );

    let schema = Arc::new(Schema::new(vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
        labels_field,
        samples_list_field(),
    ]));

    let mut name_b = StringViewBuilder::with_capacity(total_chunks);
    let mut sid_b = UInt64Builder::with_capacity(total_chunks);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(total_chunks);
    let mut offsets: Vec<i32> = Vec::with_capacity(total_chunks + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);

    for s in &ds.series {
        let step = max_chunk.unwrap_or(s.timestamps.len().max(1));
        let mut start = 0;
        while start < s.timestamps.len() {
            let end = (start + step).min(s.timestamps.len());
            name_b.append_value(&s.name);
            sid_b.append_value(s.series_id);
            min_ts_b.append_value(s.timestamps[start]);
            max_ts_b.append_value(s.timestamps[end - 1]);
            flat_ts.extend_from_slice(&s.timestamps[start..end]);
            flat_val.extend_from_slice(&s.values[start..end]);
            offsets.push(flat_ts.len() as i32);
            start = end;
        }
    }

    let sample_struct = StructArray::try_new(
        sample_struct_fields(),
        vec![
            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
        ],
        None,
    )
    .unwrap();
    let samples_list = ListArray::try_new(
        Arc::new(Field::new(
            "item",
            DataType::Struct(sample_struct_fields()),
            false,
        )),
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        Arc::new(sample_struct),
        None,
    )
    .unwrap();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(name_b.finish()),
            Arc::new(sid_b.finish()),
            Arc::new(min_ts_b.finish()),
            Arc::new(max_ts_b.finish()),
            labels_arr,
            Arc::new(samples_list),
        ],
    )
    .unwrap()
}

/// Canonical 4-column Vortex `DType` for unshredded Variant chunk storage without top-level
/// `min_ts`/`max_ts` (`__name__: Utf8`, `series_id: U64`, `labels: Variant`,
/// `samples: List<Struct<timestamp: I64, value: F64>>`).
pub fn unshredded_vortex_dtype() -> DType {
    DType::Struct(
        StructFields::from_iter([
            ("__name__", DType::Utf8(Nullability::NonNullable)),
            (
                "series_id",
                DType::Primitive(PType::U64, Nullability::NonNullable),
            ),
            ("labels", DType::Variant(Nullability::NonNullable)),
            (
                "samples",
                DType::List(
                    Arc::new(DType::Struct(
                        StructFields::from_iter([
                            (
                                "timestamp",
                                DType::Primitive(PType::I64, Nullability::NonNullable),
                            ),
                            (
                                "value",
                                DType::Primitive(PType::F64, Nullability::NonNullable),
                            ),
                        ]),
                        Nullability::NonNullable,
                    )),
                    Nullability::NonNullable,
                ),
            ),
        ]),
        Nullability::NonNullable,
    )
}

/// Builds an unshredded Arrow `VariantArray` (`metadata`, `value`, no `typed_value`) tagged with
/// `ARROW:extension:name = "arrow.parquet.variant"`.
fn build_unshredded_labels_variant(ds: &Dataset) -> (Field, ArrayRef) {
    let mut vb = VariantArrayBuilder::new(ds.series.len());
    for s in &ds.series {
        let mut obj = vb.new_object();
        for (k, v) in HOT_LABELS.iter().zip(s.hot.iter()) {
            obj.insert(k, v.as_str());
        }
        for (kidx, v) in &s.extra {
            obj.insert(ds.extra_label_names[*kidx].as_str(), v.as_str());
        }
        obj.finish();
    }
    let unshredded: VariantArray = vb.build();

    let mut field = unshredded.field("labels");
    let mut meta: HashMap<String, String> = field.metadata().clone().into();
    meta.insert(
        "ARROW:extension:name".to_string(),
        "arrow.parquet.variant".to_string(),
    );
    meta.entry("ARROW:extension:metadata".to_string())
        .or_default();
    field = field.with_metadata(meta);

    (field, Arc::new(unshredded.into_inner()))
}

fn build_chunk_unshredded_variant(ds: &Dataset) -> RecordBatch {
    let ns = ds.series.len();
    let (labels_field, labels_arr) = build_unshredded_labels_variant(ds);

    let schema = Arc::new(Schema::new(vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        labels_field,
        samples_list_field(),
    ]));

    let mut name_b = StringViewBuilder::with_capacity(ns);
    let mut sid_b = UInt64Builder::with_capacity(ns);
    let mut offsets: Vec<i32> = Vec::with_capacity(ns + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);

    for s in &ds.series {
        name_b.append_value(&s.name);
        sid_b.append_value(s.series_id);
        flat_ts.extend_from_slice(&s.timestamps);
        flat_val.extend_from_slice(&s.values);
        offsets.push(flat_ts.len() as i32);
    }

    let sample_struct = StructArray::try_new(
        sample_struct_fields(),
        vec![
            Arc::new(TimestampMillisecondArray::from(flat_ts)) as ArrayRef,
            Arc::new(Float64Array::from(flat_val)) as ArrayRef,
        ],
        None,
    )
    .unwrap();
    let samples_list = ListArray::try_new(
        Arc::new(Field::new(
            "item",
            DataType::Struct(sample_struct_fields()),
            false,
        )),
        OffsetBuffer::new(ScalarBuffer::from(offsets)),
        Arc::new(sample_struct),
        None,
    )
    .unwrap();

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(name_b.finish()),
            Arc::new(sid_b.finish()),
            labels_arr,
            Arc::new(samples_list),
        ],
    )
    .unwrap()
}

/// Builds the 4-column unshredded Variant chunk directly as native Vortex arrays matching
/// [`unshredded_vortex_dtype`] without constructing any Arrow `RecordBatch` or schema.
fn build_chunk_unshredded_variant_native(ds: &Dataset) -> VxArrayRef {
    let ns = ds.series.len();
    let alloc = BufferAllocatorRef::statically_allocated();
    let mut name_b = VxVarBinViewBuilder::with_capacity_in(
        DType::Utf8(Nullability::NonNullable),
        ns,
        alloc.clone(),
    );
    let mut sid_vec: Vec<u64> = Vec::with_capacity(ns);
    let mut meta_b = VxVarBinViewBuilder::with_capacity_in(
        DType::Binary(Nullability::NonNullable),
        ns,
        alloc.clone(),
    );
    let mut val_b =
        VxVarBinViewBuilder::with_capacity_in(DType::Binary(Nullability::NonNullable), ns, alloc);
    let mut offsets: Vec<u32> = Vec::with_capacity(ns + 1);
    offsets.push(0);
    let mut flat_ts: Vec<i64> = Vec::with_capacity(ds.total_samples);
    let mut flat_val: Vec<f64> = Vec::with_capacity(ds.total_samples);

    for s in &ds.series {
        name_b.append_value(s.name.as_bytes());
        sid_vec.push(s.series_id);

        let mut vb = VariantBuilder::new();
        {
            let mut obj = vb.new_object();
            for (k, v) in HOT_LABELS.iter().zip(s.hot.iter()) {
                obj.insert(k, v.as_str());
            }
            for (kidx, v) in &s.extra {
                obj.insert(ds.extra_label_names[*kidx].as_str(), v.as_str());
            }
            obj.finish();
        }
        let (meta_bytes, val_bytes) = vb.finish();
        meta_b.append_value(&meta_bytes);
        val_b.append_value(&val_bytes);

        flat_ts.extend_from_slice(&s.timestamps);
        flat_val.extend_from_slice(&s.values);
        offsets.push(flat_ts.len() as u32);
    }

    let names_arr = name_b.finish();
    let sid_arr =
        VxPrimitiveArray::new(VxBuffer::from(sid_vec), VxValidity::NonNullable).into_array();
    let labels_arr = ParquetVariant::try_new(
        VxValidity::NonNullable,
        meta_b.finish(),
        Some(val_b.finish()),
        None,
    )
    .expect("native parquet variant")
    .into_array();

    let total_samples = flat_ts.len();
    let ts_arr =
        VxPrimitiveArray::new(VxBuffer::from(flat_ts), VxValidity::NonNullable).into_array();
    let val_arr =
        VxPrimitiveArray::new(VxBuffer::from(flat_val), VxValidity::NonNullable).into_array();
    let sample_struct = VxStructArray::try_new(
        FieldNames::from(["timestamp", "value"]),
        vec![ts_arr, val_arr],
        total_samples,
        VxValidity::NonNullable,
    )
    .expect("native sample struct")
    .into_array();

    let offsets_arr =
        VxPrimitiveArray::new(VxBuffer::from(offsets), VxValidity::NonNullable).into_array();
    let mut ctx = VortexSession::default().create_execution_ctx();
    let samples_list = VxListArray::try_new(
        sample_struct,
        offsets_arr,
        VxValidity::NonNullable,
        &mut ctx,
    )
    .expect("native samples list")
    .into_array();

    VxStructArray::try_new(
        FieldNames::from(["__name__", "series_id", "labels", "samples"]),
        vec![names_arr, sid_arr, labels_arr, samples_list],
        ns,
        VxValidity::NonNullable,
    )
    .expect("native root struct")
    .into_array()
}

fn build_two_table(ds: &Dataset) -> (RecordBatch, RecordBatch) {
    let ns = ds.series.len();
    let extra_len = ds.extra_label_names.len();
    let mut s_fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("series_ordinal", DataType::UInt32, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
    ];
    for l in HOT_LABELS {
        s_fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    for l in &ds.extra_label_names {
        s_fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    let s_schema = Arc::new(Schema::new(s_fields));

    let mut name_b = StringViewBuilder::with_capacity(ns);
    let mut sid_b = UInt64Builder::with_capacity(ns);
    let mut ord_b = UInt32Builder::with_capacity(ns);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(ns);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(ns);
    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(ns))
        .collect();
    let mut extra_b: Vec<StringViewBuilder> = (0..extra_len)
        .map(|_| StringViewBuilder::with_capacity(ns))
        .collect();
    let mut extra_lookup: Vec<Option<&str>> = vec![None; extra_len];

    let p_schema = Arc::new(Schema::new(vec![
        Field::new("series_ordinal", DataType::UInt32, false),
        Field::new("timestamp_ms", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
        histogram_placeholder_field(),
    ]));
    let mut p_ord_b = UInt32Builder::with_capacity(ds.total_samples);
    let mut p_ts_b = TimestampMillisecondBuilder::with_capacity(ds.total_samples);
    let mut p_val_b = Float64Builder::with_capacity(ds.total_samples);
    let mut p_hist_b = NullBuilder::new();
    p_hist_b.append_nulls(ds.total_samples);

    for (ord, s) in ds.series.iter().enumerate() {
        let ord_u32 = ord as u32;
        extra_lookup.fill(None);
        for (kidx, v) in &s.extra {
            extra_lookup[*kidx] = Some(v.as_str());
        }
        name_b.append_value(&s.name);
        sid_b.append_value(s.series_id);
        ord_b.append_value(ord_u32);
        min_ts_b.append_value(s.timestamps[0]);
        max_ts_b.append_value(*s.timestamps.last().unwrap());
        for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
            b.append_value(val);
        }
        for e in 0..extra_len {
            match extra_lookup[e] {
                Some(v) => extra_b[e].append_value(v),
                None => extra_b[e].append_null(),
            }
        }
        for i in 0..s.timestamps.len() {
            p_ord_b.append_value(ord_u32);
            p_ts_b.append_value(s.timestamps[i]);
            p_val_b.append_value(s.values[i]);
        }
    }

    let mut s_cols: Vec<ArrayRef> = Vec::with_capacity(5 + HOT_LABELS.len() + extra_len);
    s_cols.push(Arc::new(name_b.finish()));
    s_cols.push(Arc::new(sid_b.finish()));
    s_cols.push(Arc::new(ord_b.finish()));
    s_cols.push(Arc::new(min_ts_b.finish()));
    s_cols.push(Arc::new(max_ts_b.finish()));
    for mut b in hot_b {
        s_cols.push(Arc::new(b.finish()));
    }
    for mut b in extra_b {
        s_cols.push(Arc::new(b.finish()));
    }

    let series_batch = RecordBatch::try_new(s_schema, s_cols).unwrap();
    let samples_batch = RecordBatch::try_new(
        p_schema,
        vec![
            Arc::new(p_ord_b.finish()),
            Arc::new(p_ts_b.finish()),
            Arc::new(p_val_b.finish()),
            Arc::new(p_hist_b.finish()),
        ],
    )
    .unwrap();
    (series_batch, samples_batch)
}

/// Builds the 4-table normalized OTAP (OpenTelemetry Arrow Protocol) metrics schema following
/// `open-telemetry/otel-arrow` and `prometheus/scrape.rs`:
/// - `univariate_metrics`: `(id: UInt16, resource: Struct<id: UInt16>, metric_type: UInt8, name: Utf8)`
/// - `resource_attrs`: `(parent_id: UInt16, key: Utf8, type: UInt8, str: Utf8)` for `(cluster, namespace, job, instance)`
/// - `number_data_points`: `(id: UInt32, parent_id: UInt16, time_unix_nano: Timestamp(ns, UTC), double_value: Float64, flags: UInt32)`
/// - `number_dp_attrs`: `(parent_id: UInt32, key: Utf8, type: UInt8, str: Utf8)` for `pod` + metric-specific labels
fn build_otap(ds: &Dataset) -> (RecordBatch, RecordBatch, RecordBatch, RecordBatch) {
    // 1. Deduplicate resources by (cluster, namespace, job, instance).
    let mut resource_map: HashMap<(&str, &str, &str, &str), u16> = HashMap::new();
    let mut ra_parent = UInt16Builder::new();
    let mut ra_key = StringBuilder::new();
    let mut ra_type = UInt8Builder::new();
    let mut ra_str = StringBuilder::new();

    // 2. Deduplicate UnivariateMetrics by (resource_id, metric_name).
    let mut metric_map: HashMap<(u16, &str), u16> = HashMap::new();
    let mut m_id = UInt16Builder::new();
    let mut m_res_id = UInt16Builder::new();
    let mut m_type = UInt8Builder::new();
    let mut m_name = StringBuilder::new();

    // 3. Data points and per-data-point EAV attributes.
    let mut dp_id = UInt32Builder::with_capacity(ds.total_samples);
    let mut dp_parent = UInt16Builder::with_capacity(ds.total_samples);
    let mut dp_ts =
        TimestampNanosecondBuilder::with_capacity(ds.total_samples).with_timezone("UTC");
    let mut dp_val = Float64Builder::with_capacity(ds.total_samples);
    let mut dp_flags = UInt32Builder::with_capacity(ds.total_samples);

    let est_attrs = ds.total_samples * 6;
    let mut dpa_parent = UInt32Builder::with_capacity(est_attrs);
    let mut dpa_key = StringBuilder::with_capacity(est_attrs, est_attrs * 8);
    let mut dpa_type = UInt8Builder::with_capacity(est_attrs);
    let mut dpa_str = StringBuilder::with_capacity(est_attrs, est_attrs * 12);

    let mut next_dp_id: u32 = 0;

    for s in &ds.series {
        let res_key = (
            s.hot[0].as_str(),
            s.hot[1].as_str(),
            s.hot[2].as_str(),
            s.hot[3].as_str(),
        );
        let next_res_id = resource_map.len() as u16;
        let res_id = *resource_map.entry(res_key).or_insert_with(|| {
            let id = next_res_id;
            for (k, v) in [
                ("cluster", res_key.0),
                ("namespace", res_key.1),
                ("job", res_key.2),
                ("instance", res_key.3),
            ] {
                ra_parent.append_value(id);
                ra_key.append_value(k);
                ra_type.append_value(1); // AttributeValueType::Str
                ra_str.append_value(v);
            }
            id
        });

        let next_metric_id = metric_map.len() as u16;
        let metric_id = *metric_map
            .entry((res_id, s.name.as_str()))
            .or_insert_with(|| {
                let id = next_metric_id;
                m_id.append_value(id);
                m_res_id.append_value(res_id);
                m_type.append_value(if s.name.ends_with("_total") || s.name.ends_with("_sum") {
                    2 // Sum
                } else {
                    1 // Gauge
                });
                m_name.append_value(&s.name);
                id
            });

        for i in 0..s.timestamps.len() {
            let cur_dp = next_dp_id;
            next_dp_id += 1;
            dp_id.append_value(cur_dp);
            dp_parent.append_value(metric_id);
            dp_ts.append_value(s.timestamps[i] * 1_000_000);
            let v = s.values[i];
            if v.to_bits() == STALE_NAN_BITS {
                dp_val.append_value(0.0);
                dp_flags.append_value(1); // DATA_POINT_FLAG_NO_RECORDED_VALUE
            } else {
                dp_val.append_value(v);
                dp_flags.append_value(0);
            }

            // pod + metric-specific labels as data point attributes.
            dpa_parent.append_value(cur_dp);
            dpa_key.append_value("pod");
            dpa_type.append_value(1);
            dpa_str.append_value(&s.hot[4]);
            for (kidx, val) in &s.extra {
                dpa_parent.append_value(cur_dp);
                dpa_key.append_value(&ds.extra_label_names[*kidx]);
                dpa_type.append_value(1);
                dpa_str.append_value(val);
            }
        }
    }

    let res_struct_fields = Fields::from(vec![Field::new("id", DataType::UInt16, false)]);
    let res_struct = StructArray::try_new(
        res_struct_fields.clone(),
        vec![Arc::new(m_res_id.finish()) as ArrayRef],
        None,
    )
    .unwrap();

    let metrics_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::UInt16, false),
        Field::new("resource", DataType::Struct(res_struct_fields), false),
        Field::new("metric_type", DataType::UInt8, false),
        Field::new("name", DataType::Utf8, false),
    ]));
    let univariate_metrics = RecordBatch::try_new(
        metrics_schema,
        vec![
            Arc::new(m_id.finish()),
            Arc::new(res_struct),
            Arc::new(m_type.finish()),
            Arc::new(m_name.finish()),
        ],
    )
    .unwrap();

    let attrs_schema = Arc::new(Schema::new(vec![
        Field::new("parent_id", DataType::UInt16, false),
        Field::new("key", DataType::Utf8, false),
        Field::new("type", DataType::UInt8, false),
        Field::new("str", DataType::Utf8, false),
    ]));
    let resource_attrs = RecordBatch::try_new(
        attrs_schema,
        vec![
            Arc::new(ra_parent.finish()),
            Arc::new(ra_key.finish()),
            Arc::new(ra_type.finish()),
            Arc::new(ra_str.finish()),
        ],
    )
    .unwrap();

    let dp_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::UInt32, false),
        Field::new("parent_id", DataType::UInt16, false),
        Field::new(
            "time_unix_nano",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())),
            false,
        ),
        Field::new("double_value", DataType::Float64, false),
        Field::new("flags", DataType::UInt32, false),
    ]));
    let number_data_points = RecordBatch::try_new(
        dp_schema,
        vec![
            Arc::new(dp_id.finish()),
            Arc::new(dp_parent.finish()),
            Arc::new(dp_ts.finish()),
            Arc::new(dp_val.finish()),
            Arc::new(dp_flags.finish()),
        ],
    )
    .unwrap();

    let dpa_schema = Arc::new(Schema::new(vec![
        Field::new("parent_id", DataType::UInt32, false),
        Field::new("key", DataType::Utf8, false),
        Field::new("type", DataType::UInt8, false),
        Field::new("str", DataType::Utf8, false),
    ]));
    let number_dp_attrs = RecordBatch::try_new(
        dpa_schema,
        vec![
            Arc::new(dpa_parent.finish()),
            Arc::new(dpa_key.finish()),
            Arc::new(dpa_type.finish()),
            Arc::new(dpa_str.finish()),
        ],
    )
    .unwrap();

    (
        univariate_metrics,
        resource_attrs,
        number_data_points,
        number_dp_attrs,
    )
}

/// Builds the two-table hybrid layout:
/// - `series`: 1 row/series with fixed schema (`__name__`, `series_id`, `series_ordinal`, `min_ts`,
///   `max_ts`, 5 hot `lbl_<k>`, and `lbl__extra: Map<Utf8, Utf8>`).
/// - `samples`: fixed 4-column sample table (`series_ordinal`, `timestamp_ms`, `value`, `histogram`).
fn build_two_table_hybrid(ds: &Dataset) -> (RecordBatch, RecordBatch) {
    let ns = ds.series.len();
    let mut s_fields = vec![
        Field::new("__name__", DataType::Utf8View, false),
        Field::new("series_id", DataType::UInt64, false),
        Field::new("series_ordinal", DataType::UInt32, false),
        Field::new("min_ts", ts_ms_type(), false),
        Field::new("max_ts", ts_ms_type(), false),
    ];
    for l in HOT_LABELS {
        s_fields.push(Field::new(label_col_name(l), DataType::Utf8View, true));
    }
    s_fields.push(extra_map_field());
    let s_schema = Arc::new(Schema::new(s_fields));

    let mut name_b = StringViewBuilder::with_capacity(ns);
    let mut sid_b = UInt64Builder::with_capacity(ns);
    let mut ord_b = UInt32Builder::with_capacity(ns);
    let mut min_ts_b = TimestampMillisecondBuilder::with_capacity(ns);
    let mut max_ts_b = TimestampMillisecondBuilder::with_capacity(ns);
    let mut hot_b: Vec<StringViewBuilder> = (0..HOT_LABELS.len())
        .map(|_| StringViewBuilder::with_capacity(ns))
        .collect();
    let mut map_b = new_map_builder(ns);

    let p_schema = Arc::new(Schema::new(vec![
        Field::new("series_ordinal", DataType::UInt32, false),
        Field::new("timestamp_ms", ts_ms_type(), false),
        Field::new("value", DataType::Float64, false),
        histogram_placeholder_field(),
    ]));
    let mut p_ord_b = UInt32Builder::with_capacity(ds.total_samples);
    let mut p_ts_b = TimestampMillisecondBuilder::with_capacity(ds.total_samples);
    let mut p_val_b = Float64Builder::with_capacity(ds.total_samples);
    let mut p_hist_b = NullBuilder::new();
    p_hist_b.append_nulls(ds.total_samples);

    for (ord, s) in ds.series.iter().enumerate() {
        let ord_u32 = ord as u32;
        name_b.append_value(&s.name);
        sid_b.append_value(s.series_id);
        ord_b.append_value(ord_u32);
        min_ts_b.append_value(s.timestamps[0]);
        max_ts_b.append_value(*s.timestamps.last().unwrap());
        for (b, val) in hot_b.iter_mut().zip(s.hot.iter()) {
            b.append_value(val);
        }
        append_map_row(&mut map_b, &ds.extra_label_names, &s.extra);
        for i in 0..s.timestamps.len() {
            p_ord_b.append_value(ord_u32);
            p_ts_b.append_value(s.timestamps[i]);
            p_val_b.append_value(s.values[i]);
        }
    }

    let mut s_cols: Vec<ArrayRef> = Vec::with_capacity(6 + HOT_LABELS.len());
    s_cols.push(Arc::new(name_b.finish()));
    s_cols.push(Arc::new(sid_b.finish()));
    s_cols.push(Arc::new(ord_b.finish()));
    s_cols.push(Arc::new(min_ts_b.finish()));
    s_cols.push(Arc::new(max_ts_b.finish()));
    for mut b in hot_b {
        s_cols.push(Arc::new(b.finish()));
    }
    s_cols.push(Arc::new(map_b.finish()));

    let series_batch = RecordBatch::try_new(s_schema, s_cols).unwrap();
    let samples_batch = RecordBatch::try_new(
        p_schema,
        vec![
            Arc::new(p_ord_b.finish()),
            Arc::new(p_ts_b.finish()),
            Arc::new(p_val_b.finish()),
            Arc::new(p_hist_b.finish()),
        ],
    )
    .unwrap();
    (series_batch, samples_batch)
}
