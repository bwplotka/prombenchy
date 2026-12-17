use std::sync::Arc;

use arrow_array::builder::Int64Builder;
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{
    ArrayRef, Float64Array, ListArray, RecordBatch, StructArray, TimestampMillisecondArray,
};
use arrow_buffer::{OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use futures::TryStreamExt;
use vortex::array::{ArrayRef as VxArrayRef, VortexSessionExecute};
use vortex::arrow::{ArrowSessionExt, ExecuteArrowExt};
use vortex::buffer::{ByteBuffer, ByteBufferMut};
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteStrategyBuilder, WriteSummary,
};
use vortex::session::VortexSession;

use crate::dataset::{STALE_NAN, STALE_NAN_BITS};
use crate::layouts::{LayoutInput, sample_struct_fields, samples_list_field};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Default Vortex BtrBlocks adaptive compressor (ALP, FastLanes, RunEnd, Dict, FSST).
    Default,
    /// Compact Vortex preset (Pco for numerics + Zstd for strings/binary).
    Compact,
}

impl Preset {
    pub const ALL: [Preset; 2] = [Preset::Default, Preset::Compact];

    pub fn name(self) -> &'static str {
        match self {
            Preset::Default => "default",
            Preset::Compact => "compact",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == s)
    }
}

#[derive(Clone)]
pub enum WrittenLayout {
    Single {
        bytes: ByteBuffer,
        schema: SchemaRef,
    },
    VortexNative {
        bytes: ByteBuffer,
    },
    TwoTable {
        series_bytes: ByteBuffer,
        series_schema: SchemaRef,
        samples_bytes: ByteBuffer,
        samples_schema: SchemaRef,
    },
    Otap {
        metrics_bytes: ByteBuffer,
        metrics_schema: SchemaRef,
        resource_attrs_bytes: ByteBuffer,
        resource_attrs_schema: SchemaRef,
        dp_bytes: ByteBuffer,
        dp_schema: SchemaRef,
        dp_attrs_bytes: ByteBuffer,
        dp_attrs_schema: SchemaRef,
    },
}

impl WrittenLayout {
    pub fn total_bytes(&self) -> usize {
        match self {
            WrittenLayout::Single { bytes, .. } | WrittenLayout::VortexNative { bytes } => {
                bytes.len()
            }
            WrittenLayout::TwoTable {
                series_bytes,
                samples_bytes,
                ..
            } => series_bytes.len() + samples_bytes.len(),
            WrittenLayout::Otap {
                metrics_bytes,
                resource_attrs_bytes,
                dp_bytes,
                dp_attrs_bytes,
                ..
            } => {
                metrics_bytes.len()
                    + resource_attrs_bytes.len()
                    + dp_bytes.len()
                    + dp_attrs_bytes.len()
            }
        }
    }
}

pub async fn write_vortex_array(
    session: &VortexSession,
    arr: &VxArrayRef,
    preset: Preset,
) -> (ByteBuffer, WriteSummary) {
    let mut opts = session.write_options();
    if preset == Preset::Compact {
        let strat = WriteStrategyBuilder::from_session(session)
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(session).with_compact(),
            )
            .build();
        opts = opts.with_strategy(strat);
    }
    let mut buf = ByteBufferMut::empty();
    let summary = opts
        .write(&mut buf, arr.clone().to_array_stream())
        .await
        .expect("vortex write");
    (buf.freeze(), summary)
}

pub async fn write_vortex_batch(
    session: &VortexSession,
    batch: &RecordBatch,
    preset: Preset,
) -> (ByteBuffer, WriteSummary) {
    let arr: VxArrayRef = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), batch.schema().as_ref())
        .expect("arrow -> vortex");
    write_vortex_array(session, &arr, preset).await
}

pub async fn write_layout(
    session: &VortexSession,
    input: &LayoutInput,
    preset: Preset,
) -> (WrittenLayout, Vec<(String, u64)>) {
    match input {
        LayoutInput::Single(batch) => {
            let (bytes, summary) = write_vortex_batch(session, batch, preset).await;
            let col_sizes = summary
                .compressed_column_sizes()
                .unwrap_or_default()
                .into_iter()
                .zip(batch.schema().fields().iter())
                .map(|(sz, f)| (f.name().clone(), sz))
                .collect();
            (
                WrittenLayout::Single {
                    bytes,
                    schema: batch.schema(),
                },
                col_sizes,
            )
        }
        LayoutInput::VortexNative(arr) => {
            let (bytes, summary) = write_vortex_array(session, arr, preset).await;
            let field_names: Vec<String> = arr
                .dtype()
                .as_struct_fields_opt()
                .map(|sf| sf.names().iter().map(|n| n.to_string()).collect())
                .unwrap_or_default();
            let col_sizes = summary
                .compressed_column_sizes()
                .unwrap_or_default()
                .into_iter()
                .zip(field_names)
                .map(|(sz, name)| (name, sz))
                .collect();
            (WrittenLayout::VortexNative { bytes }, col_sizes)
        }
        LayoutInput::TwoTable { series, samples } => {
            let (series_bytes, s_sum) = write_vortex_batch(session, series, preset).await;
            let (samples_bytes, p_sum) = write_vortex_batch(session, samples, preset).await;
            let mut col_sizes: Vec<(String, u64)> = s_sum
                .compressed_column_sizes()
                .unwrap_or_default()
                .into_iter()
                .zip(series.schema().fields().iter())
                .map(|(sz, f)| (format!("series.{}", f.name()), sz))
                .collect();
            col_sizes.extend(
                p_sum
                    .compressed_column_sizes()
                    .unwrap_or_default()
                    .into_iter()
                    .zip(samples.schema().fields().iter())
                    .map(|(sz, f)| (format!("samples.{}", f.name()), sz)),
            );
            (
                WrittenLayout::TwoTable {
                    series_bytes,
                    series_schema: series.schema(),
                    samples_bytes,
                    samples_schema: samples.schema(),
                },
                col_sizes,
            )
        }
        LayoutInput::Otap {
            univariate_metrics,
            resource_attrs,
            number_data_points,
            number_dp_attrs,
        } => {
            let (metrics_bytes, m_sum) =
                write_vortex_batch(session, univariate_metrics, preset).await;
            let (resource_attrs_bytes, ra_sum) =
                write_vortex_batch(session, resource_attrs, preset).await;
            let (dp_bytes, dp_sum) = write_vortex_batch(session, number_data_points, preset).await;
            let (dp_attrs_bytes, dpa_sum) =
                write_vortex_batch(session, number_dp_attrs, preset).await;
            let mut col_sizes = Vec::new();
            for (prefix, sum, batch) in [
                ("otap.metrics", m_sum, univariate_metrics),
                ("otap.res_attrs", ra_sum, resource_attrs),
                ("otap.dp", dp_sum, number_data_points),
                ("otap.dp_attrs", dpa_sum, number_dp_attrs),
            ] {
                col_sizes.extend(
                    sum.compressed_column_sizes()
                        .unwrap_or_default()
                        .into_iter()
                        .zip(batch.schema().fields().iter())
                        .map(|(sz, f)| (format!("{prefix}.{}", f.name()), sz)),
                );
            }
            (
                WrittenLayout::Otap {
                    metrics_bytes,
                    metrics_schema: univariate_metrics.schema(),
                    resource_attrs_bytes,
                    resource_attrs_schema: resource_attrs.schema(),
                    dp_bytes,
                    dp_schema: number_data_points.schema(),
                    dp_attrs_bytes,
                    dp_attrs_schema: number_dp_attrs.schema(),
                },
                col_sizes,
            )
        }
    }
}

pub fn open_buffer(session: &VortexSession, bytes: ByteBuffer) -> VortexFile {
    session
        .open_options()
        .open_buffer(bytes)
        .expect("open vortex buffer")
}

/// Verifies exact IEEE-754 bit preservation of Prometheus `STALE_NAN` (`0x7ff0_0000_0000_0002`)
/// alongside normal quiet NaN (`f64::NAN`) across both presets on flat `Float64` and nested
/// `List<Struct<timestamp, value>>`.
pub async fn verify_stale_nan(session: &VortexSession, preset: Preset) -> Vec<(String, bool, u64)> {
    let mut results = Vec::new();
    let n = 4096usize;
    let mut vals = Vec::with_capacity(n);
    for i in 0..n {
        if i == 100 || i == 2048 || i == 4095 {
            vals.push(STALE_NAN);
        } else if i == 500 {
            vals.push(f64::NAN);
        } else {
            vals.push((i as f64) * 0.25);
        }
    }

    // 1. Flat Float64 column.
    let schema = Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Int64, false),
        Field::new("value", DataType::Float64, false),
    ]));
    let mut ts_b = Int64Builder::with_capacity(n);
    for i in 0..n {
        ts_b.append_value(1_760_000_000_000 + (i as i64) * 15_000);
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(ts_b.finish()),
            Arc::new(Float64Array::from(vals.clone())),
        ],
    )
    .unwrap();
    let (bytes, _) = write_vortex_batch(session, &batch, preset).await;
    let file = open_buffer(session, bytes);
    let mut stream = file.scan().unwrap().into_array_stream().unwrap();
    let target_field = Field::new_struct("", schema.fields().clone(), false);
    let mut ctx = session.create_execution_ctx();
    let mut decoded = Vec::new();
    while let Some(arr) = stream.try_next().await.unwrap() {
        let a = arr.execute_arrow(Some(&target_field), &mut ctx).unwrap();
        let rb = RecordBatch::from(a.as_struct().clone());
        let fa = rb.column(1).as_primitive::<Float64Type>();
        decoded.extend_from_slice(fa.values());
    }
    let flat_bits = decoded[100].to_bits();
    let flat_ok = [100usize, 2048, 4095]
        .into_iter()
        .all(|idx| decoded[idx].to_bits() == STALE_NAN_BITS)
        && decoded[500].is_nan()
        && decoded[500].to_bits() != STALE_NAN_BITS;
    results.push((format!("{}/flat_f64", preset.name()), flat_ok, flat_bits));

    // 2. Nested List<Struct<timestamp, value>> column.
    let list_schema = Arc::new(Schema::new(vec![samples_list_field()]));
    let ts_arr = Arc::new(TimestampMillisecondArray::from_iter_values(
        (0..n).map(|i| 1_760_000_000_000 + (i as i64) * 15_000),
    )) as ArrayRef;
    let val_arr = Arc::new(Float64Array::from(vals)) as ArrayRef;
    let st = StructArray::try_new(sample_struct_fields(), vec![ts_arr, val_arr], None).unwrap();
    let offsets = OffsetBuffer::new(ScalarBuffer::from(
        (0..=n).step_by(128).map(|x| x as i32).collect::<Vec<_>>(),
    ));
    let list_arr = ListArray::try_new(
        Arc::new(Field::new(
            "item",
            DataType::Struct(sample_struct_fields()),
            false,
        )),
        offsets,
        Arc::new(st),
        None,
    )
    .unwrap();
    let lbatch = RecordBatch::try_new(Arc::clone(&list_schema), vec![Arc::new(list_arr)]).unwrap();
    let (lbytes, _) = write_vortex_batch(session, &lbatch, preset).await;
    let lfile = open_buffer(session, lbytes);
    let mut lstream = lfile.scan().unwrap().into_array_stream().unwrap();
    let ltarget_field = Field::new_struct("", list_schema.fields().clone(), false);
    let mut ldecoded = Vec::new();
    while let Some(arr) = lstream.try_next().await.unwrap() {
        let a = arr.execute_arrow(Some(&ltarget_field), &mut ctx).unwrap();
        let rb = RecordBatch::from(a.as_struct().clone());
        let la = rb.column(0).as_list::<i32>();
        let inner = la.values().as_struct();
        let fa = inner.column(1).as_primitive::<Float64Type>();
        ldecoded.extend_from_slice(fa.values());
    }
    let list_bits = ldecoded[100].to_bits();
    let list_ok = [100usize, 2048, 4095]
        .into_iter()
        .all(|idx| ldecoded[idx].to_bits() == STALE_NAN_BITS)
        && ldecoded[500].is_nan()
        && ldecoded[500].to_bits() != STALE_NAN_BITS;
    results.push((
        format!("{}/list_struct_f64", preset.name()),
        list_ok,
        list_bits,
    ));

    results
}
