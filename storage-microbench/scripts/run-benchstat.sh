#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root_dir="$(cd "${script_dir}/.." && pwd)"
cd "${root_dir}"

results_dir="${RESULTS_DIR:-results}"
bench_count="${BENCH_COUNT:-6}"
bench_time="${BENCH_TIME:-200ms}"
bench_filter="${BENCH_FILTER:-.}"
layouts_csv="${LAYOUTS:-sample_wide,sample_hybrid,sample_shredded_variant,chunk120_wide,chunk120_split_wide,chunk120_hybrid,chunk2h_wide,chunk2h_hybrid,chunk2h_shredded_variant,chunk2h_hot_variant,chunk2h_unshredded_variant,chunk2h_unshredded_variant_native,two_table,two_table_hybrid,otap}"

mkdir -p "${results_dir}"

echo ">> Building layouts benchmark binary..."
bench_bin="$(cargo bench --no-run --bench layouts --message-format=json \
  | python3 -c 'import json,sys
exe = ""
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "layouts" and m.get("executable"):
        exe = m["executable"]
if exe:
    print(exe)
')"

if [[ -z "${bench_bin}" ]]; then
  echo "ERROR: failed to locate compiled layouts benchmark binary" >&2
  exit 1
fi

IFS=',' read -r -a layouts <<< "${layouts_csv}"
files=()
col_order=""

for layout in "${layouts[@]}"; do
  layout="${layout// /}"
  [[ -z "${layout}" ]] && continue
  out="${results_dir}/${layout}.txt"
  echo ">> Running layout=${layout} (count=${bench_count}, benchtime=${bench_time}, filter=${bench_filter})..."
  LAYOUT="${layout}" "${bench_bin}" \
    -bench "${bench_filter}" \
    -benchmem \
    -benchtime "${bench_time}" \
    -count "${bench_count}" > "${out}"
  files+=("${out}")
  col_order="${col_order:+${col_order} }${layout}"
done

if command -v benchstat >/dev/null 2>&1; then
  echo ""
  echo "=== BENCHSTAT: Write ==="
  benchstat -col "layout@(${col_order})" -filter '.name:/^Write/' "${files[@]}" || true
  echo ""
  echo "=== BENCHSTAT: EncodeWrite ==="
  benchstat -col "layout@(${col_order})" -filter '.name:/^EncodeWrite/' "${files[@]}" || true
  echo ""
  echo "=== BENCHSTAT: ScanToPromql ==="
  benchstat -col "layout@(${col_order})" -filter '.name:/^ScanToPromql/' "${files[@]}" || true
  echo ""
  echo "=== BENCHSTAT: TimeRangePrune ==="
  benchstat -col "layout@(${col_order})" -filter '.name:/^TimeRangePrune/' "${files[@]}" || true
  echo ""
  echo "=== BENCHSTAT: UnifyMergeL0 ==="
  benchstat -col "layout@(${col_order})" -filter '.name:/^UnifyMergeL0/' "${files[@]}" || true
else
  echo "NOTE: install benchstat (go install golang.org/x/perf/cmd/benchstat@latest) to compare ${files[*]}"
fi
