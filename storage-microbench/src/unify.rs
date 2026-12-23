use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{ArrayRef, RecordBatch, new_null_array};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use parquet_variant_compute::{VariantArray, shred_variant, unshred_variant};
use vortex::array::arrays::ChunkedArray;
use vortex::array::{ArrayRef as VxArrayRef, IntoArray, VortexSessionExecute};
use vortex::arrow::ExecuteArrowExt;
use vortex::session::VortexSession;

use crate::layouts::Layout;
use crate::vortex_io::{
    Preset, WrittenLayout, open_buffer, write_vortex_array, write_vortex_batch,
};

async fn read_full_batch(
    session: &VortexSession,
    bytes: vortex::buffer::ByteBuffer,
    schema: &Schema,
) -> Vec<RecordBatch> {
    let file = open_buffer(session, bytes);
    let mut stream = file
        .scan()
        .expect("scan")
        .into_array_stream()
        .expect("stream");
    let target_field = Field::new_struct("", schema.fields().clone(), false);
    let mut ctx = session.create_execution_ctx();
    let mut out = Vec::new();
    while let Some(arr) = stream.try_next().await.expect("next") {
        if arr.is_empty() {
            continue;
        }
        let arrow = arr
            .execute_arrow(Some(&target_field), &mut ctx)
            .expect("vortex -> arrow");
        out.push(RecordBatch::from(arrow.as_struct().clone()));
    }
    out
}

/// Aligns batches with disjoint nullable `lbl_*` columns into one unified Arrow schema by filling
/// absent columns with null arrays, then concatenates into a single `RecordBatch`.
fn unify_wide_batches(batches: &[RecordBatch]) -> RecordBatch {
    let mut field_map: BTreeMap<String, Field> = BTreeMap::new();
    let mut core_order: Vec<String> = Vec::new();
    for b in batches {
        for f in b.schema().fields() {
            if !f.name().starts_with("lbl_") && !core_order.contains(f.name()) {
                core_order.push(f.name().clone());
            }
            field_map
                .entry(f.name().clone())
                .or_insert_with(|| f.as_ref().clone());
        }
    }

    let mut ordered_fields: Vec<Field> = Vec::with_capacity(field_map.len());
    for name in &core_order {
        if let Some(f) = field_map.remove(name) {
            ordered_fields.push(f);
        }
    }
    for (_, f) in field_map {
        ordered_fields.push(f);
    }
    let unified_schema = Arc::new(Schema::new(ordered_fields));

    let aligned: Vec<RecordBatch> = batches
        .iter()
        .map(|b| {
            let cols: Vec<ArrayRef> = unified_schema
                .fields()
                .iter()
                .map(|f| match b.schema().index_of(f.name()) {
                    Ok(idx) => b.column(idx).clone(),
                    Err(_) => new_null_array(f.data_type(), b.num_rows()),
                })
                .collect();
            RecordBatch::try_new(Arc::clone(&unified_schema), cols).expect("aligned batch")
        })
        .collect();

    arrow_select::concat::concat_batches(&unified_schema, &aligned).expect("concat unified")
}

/// Unifies differently-shredded `labels` Parquet Variant batches across L0 shards by unshredding
/// each shard's `labels` column to canonical `(metadata, value)`, concatenating, and re-shredding
/// under a shared target schema.
fn unify_variant_batches(batches: &[RecordBatch], shred_keys: &[String]) -> RecordBatch {
    let label_idx = batches[0].schema().index_of("labels").expect("labels col");
    let mut unshredded_variants: Vec<RecordBatch> = Vec::with_capacity(batches.len());
    let mut common_variant_field: Option<Field> = None;

    for b in batches {
        let va = VariantArray::try_new(b.column(label_idx).as_ref()).expect("variant");
        let u = unshred_variant(&va).expect("unshred");
        let f = common_variant_field
            .get_or_insert_with(|| {
                let mut f = u.field("labels");
                let mut meta: HashMap<String, String> = f.metadata().clone().into();
                meta.insert(
                    "ARROW:extension:name".to_string(),
                    "arrow.parquet.variant".to_string(),
                );
                meta.entry("ARROW:extension:metadata".to_string())
                    .or_default();
                f = f.with_metadata(meta);
                f
            })
            .clone();
        let mut fields: Vec<Field> = b
            .schema()
            .fields()
            .iter()
            .map(|x| x.as_ref().clone())
            .collect();
        fields[label_idx] = f;
        let mut cols = b.columns().to_vec();
        cols[label_idx] = Arc::new(u.into_inner());
        unshredded_variants
            .push(RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap());
    }

    let concat_schema = unshredded_variants[0].schema();
    let merged = arrow_select::concat::concat_batches(&concat_schema, &unshredded_variants)
        .expect("concat variant batches");

    let va = VariantArray::try_new(merged.column(label_idx).as_ref()).expect("merged variant");
    let shred_fields: arrow_schema::Fields = shred_keys
        .iter()
        .map(|k| Field::new(k, DataType::Utf8View, true))
        .collect();
    let reshredded =
        shred_variant(&va, &DataType::Struct(shred_fields)).expect("reshred unified variant");

    let mut f = reshredded.field("labels");
    let mut meta: HashMap<String, String> = f.metadata().clone().into();
    meta.insert(
        "ARROW:extension:name".to_string(),
        "arrow.parquet.variant".to_string(),
    );
    meta.entry("ARROW:extension:metadata".to_string())
        .or_default();
    f = f.with_metadata(meta);

    let mut out_fields: Vec<Field> = merged
        .schema()
        .fields()
        .iter()
        .map(|x| x.as_ref().clone())
        .collect();
    out_fields[label_idx] = f;
    let mut out_cols = merged.columns().to_vec();
    out_cols[label_idx] = Arc::new(reshredded.into_inner());
    RecordBatch::try_new(Arc::new(Schema::new(out_fields)), out_cols).unwrap()
}

/// Reads `shards` (L0 Vortex files with disjoint active label subsets), unifies their schemas,
/// and writes one merged L1 Vortex output. Returns total merged bytes.
pub async fn unify_merge_l0_shards(
    session: &VortexSession,
    layout: Layout,
    shards: &[WrittenLayout],
    preset: Preset,
    unified_shred_keys: &[String],
) -> usize {
    match layout {
        Layout::SampleWide
        | Layout::Chunk120Wide
        | Layout::Chunk120SplitWide
        | Layout::Chunk2hWide => {
            let mut all = Vec::new();
            for s in shards {
                let WrittenLayout::Single { bytes, schema } = s else {
                    unreachable!()
                };
                all.extend(read_full_batch(session, bytes.clone(), schema).await);
            }
            let unified = unify_wide_batches(&all);
            let (out, _) = write_vortex_batch(session, &unified, preset).await;
            out.len()
        }
        Layout::SampleHybrid
        | Layout::Chunk120Hybrid
        | Layout::Chunk2hHybrid
        | Layout::Chunk2hHotVariant
        | Layout::Chunk2hUnshreddedVariant => {
            // Fixed schema across all L0 shards (including fixed hot-label or unshredded Variant):
            // direct concat with zero column alignment and zero unshred/re-shred.
            let mut all = Vec::new();
            for s in shards {
                let WrittenLayout::Single { bytes, schema } = s else {
                    unreachable!()
                };
                all.extend(read_full_batch(session, bytes.clone(), schema).await);
            }
            let schema = all[0].schema();
            let merged = arrow_select::concat::concat_batches(&schema, &all).expect("concat");
            let (out, _) = write_vortex_batch(session, &merged, preset).await;
            out.len()
        }
        Layout::Chunk2hUnshreddedVariantNative => {
            // Pure Vortex-native L0 merge: identical `DType` across shards, so concatenate Vortex
            // chunks directly via `ChunkedArray` and rewrite with zero Arrow conversion.
            let mut chunks: Vec<VxArrayRef> = Vec::new();
            let mut dtype = None;
            for s in shards {
                let WrittenLayout::VortexNative { bytes } = s else {
                    unreachable!()
                };
                let file = open_buffer(session, bytes.clone());
                dtype.get_or_insert_with(|| file.dtype().clone());
                let mut stream = file
                    .scan()
                    .expect("scan")
                    .into_array_stream()
                    .expect("stream");
                while let Some(arr) = stream.try_next().await.expect("next") {
                    if !arr.is_empty() {
                        chunks.push(arr);
                    }
                }
            }
            let merged = ChunkedArray::try_new(chunks, dtype.expect("non-empty shards"))
                .expect("vortex chunked concat")
                .into_array();
            let (out, _) = write_vortex_array(session, &merged, preset).await;
            out.len()
        }
        Layout::SampleShreddedVariant | Layout::Chunk2hShreddedVariant => {
            let mut all = Vec::new();
            for s in shards {
                let WrittenLayout::Single { bytes, schema } = s else {
                    unreachable!()
                };
                all.extend(read_full_batch(session, bytes.clone(), schema).await);
            }
            let merged = unify_variant_batches(&all, unified_shred_keys);
            let (out, _) = write_vortex_batch(session, &merged, preset).await;
            out.len()
        }
        Layout::TwoTable => {
            // Series metadata tables unify wide label columns (tiny row count); sample tables have
            // an identical 4-column fixed schema and concatenate directly with zero schema work.
            let mut all_series = Vec::new();
            let mut all_samples = Vec::new();
            for s in shards {
                let WrittenLayout::TwoTable {
                    series_bytes,
                    series_schema,
                    samples_bytes,
                    samples_schema,
                } = s
                else {
                    unreachable!()
                };
                all_series
                    .extend(read_full_batch(session, series_bytes.clone(), series_schema).await);
                all_samples
                    .extend(read_full_batch(session, samples_bytes.clone(), samples_schema).await);
            }
            let unified_series = unify_wide_batches(&all_series);
            let p_schema = all_samples[0].schema();
            let merged_samples =
                arrow_select::concat::concat_batches(&p_schema, &all_samples).expect("concat");
            let (sb, _) = write_vortex_batch(session, &unified_series, preset).await;
            let (pb, _) = write_vortex_batch(session, &merged_samples, preset).await;
            sb.len() + pb.len()
        }
        Layout::TwoTableHybrid => {
            // Both `series` (hot + Map) and `samples` (4 fixed cols) have identical schemas across
            // every L0 shard, so both concatenate directly with zero schema alignment.
            let mut all_series = Vec::new();
            let mut all_samples = Vec::new();
            for s in shards {
                let WrittenLayout::TwoTable {
                    series_bytes,
                    series_schema,
                    samples_bytes,
                    samples_schema,
                } = s
                else {
                    unreachable!()
                };
                all_series
                    .extend(read_full_batch(session, series_bytes.clone(), series_schema).await);
                all_samples
                    .extend(read_full_batch(session, samples_bytes.clone(), samples_schema).await);
            }
            let s_schema = all_series[0].schema();
            let p_schema = all_samples[0].schema();
            let merged_series =
                arrow_select::concat::concat_batches(&s_schema, &all_series).expect("concat");
            let merged_samples =
                arrow_select::concat::concat_batches(&p_schema, &all_samples).expect("concat");
            let (sb, _) = write_vortex_batch(session, &merged_series, preset).await;
            let (pb, _) = write_vortex_batch(session, &merged_samples, preset).await;
            sb.len() + pb.len()
        }
        Layout::Otap => {
            // All 4 OTAP tables have fixed schemas across shards.
            let mut all_m = Vec::new();
            let mut all_ra = Vec::new();
            let mut all_dp = Vec::new();
            let mut all_dpa = Vec::new();
            for s in shards {
                let WrittenLayout::Otap {
                    metrics_bytes,
                    metrics_schema,
                    resource_attrs_bytes,
                    resource_attrs_schema,
                    dp_bytes,
                    dp_schema,
                    dp_attrs_bytes,
                    dp_attrs_schema,
                } = s
                else {
                    unreachable!()
                };
                all_m.extend(read_full_batch(session, metrics_bytes.clone(), metrics_schema).await);
                all_ra.extend(
                    read_full_batch(session, resource_attrs_bytes.clone(), resource_attrs_schema)
                        .await,
                );
                all_dp.extend(read_full_batch(session, dp_bytes.clone(), dp_schema).await);
                all_dpa.extend(
                    read_full_batch(session, dp_attrs_bytes.clone(), dp_attrs_schema).await,
                );
            }
            let mut total = 0usize;
            for group in [all_m, all_ra, all_dp, all_dpa] {
                let schema = group[0].schema();
                let merged = arrow_select::concat::concat_batches(&schema, &group).expect("concat");
                let (b, _) = write_vortex_batch(session, &merged, preset).await;
                total += b.len();
            }
            total
        }
    }
}
