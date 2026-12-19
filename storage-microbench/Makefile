SERIES?=2000
WINDOWS?=l0_1s,l0_1m,l0_5m,l1_2h
PROFILES?=normal27,wide200
VALUES?=mixed
PRESETS?=default,compact
LAYOUTS?=sample_wide,sample_hybrid,sample_shredded_variant,chunk120_wide,chunk120_split_wide,chunk120_hybrid,chunk2h_wide,chunk2h_hybrid,chunk2h_shredded_variant,chunk2h_hot_variant,chunk2h_unshredded_variant,chunk2h_unshredded_variant_native,two_table,two_table_hybrid,otap
BENCH_COUNT?=6
BENCH_TIME?=200ms
BENCH_FILTER?=.
RESULTS_DIR?=results

.PHONY: help
help: ## Display this help and any documented user-facing targets.
	@awk 'BEGIN {FS = ": ##"; printf "Usage:\n  make <target>\n\nTargets:\n"} /^[a-zA-Z0-9_\.\-\/%]+: ##/ { printf "  %-45s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

.PHONY: test
test: ## Run STALE_NAN, round-trip query, and L0 unification correctness tests across all 10 layouts.
	cargo test --release

.PHONY: lint
lint: ## Run rustfmt check and clippy.
	cargo fmt --all -- --check
	cargo clippy --all-targets -- -D warnings

.PHONY: inspect
inspect: ## Print STALE_NAN check and exact per-column byte breakdowns across windows, profiles, and layouts.
	SERIES=$(SERIES) WINDOWS=$(WINDOWS) PROFILES=$(PROFILES) VALUES=$(VALUES) PRESETS=$(PRESETS) LAYOUTS=$(LAYOUTS) \
		cargo run --release --bin inspect

.PHONY: bench
bench: ## Run benchfmt microbenchmarks across all layouts and print benchstat comparison tables.
	SERIES=$(SERIES) WINDOWS=$(WINDOWS) PROFILES=$(PROFILES) VALUES=$(VALUES) PRESETS=$(PRESETS) LAYOUTS=$(LAYOUTS) \
		BENCH_COUNT=$(BENCH_COUNT) BENCH_TIME=$(BENCH_TIME) BENCH_FILTER=$(BENCH_FILTER) RESULTS_DIR=$(RESULTS_DIR) \
		bash ./scripts/run-benchstat.sh
