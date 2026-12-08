include ../.bingo/Variables.mk

CLUSTER_NAME?=bwplotka-logbench
LOGGEN_RATE_MBPS?=5

.PHONY: help
help: ## Display this help and any documented user-facing targets.
	@awk 'BEGIN {FS = ": ##"; printf "Usage:\n  make <target>\n\nTargets:\n"} /^[a-zA-Z0-9_\.\-\/%]+: ##/ { printf "  %-45s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

.PHONY: check-deps
check-deps: $(GOMPLATE) ## Check local dependencies.
	@command -v gcloud >/dev/null 2>&1 || { echo 'Please install gcloud'; exit 1; }
	@command -v go >/dev/null 2>&1 || { echo 'Please install go'; exit 1; }
	@command -v kubectl >/dev/null 2>&1 || { echo 'Please install kubectl'; exit 1; }

.PHONY: cluster-setup
cluster-setup: check-deps ## Bootstraps the logging benchmarking GKE cluster.
	@echo "## Starting/checking logging cluster $(CLUSTER_NAME)"
	bash ./scripts/cluster-setup.sh $(CLUSTER_NAME)

.PHONY: cluster-destroy
cluster-destroy: check-deps ## Tear down the logging benchmarking GKE cluster.
	bash ./scripts/cluster-destroy.sh $(CLUSTER_NAME)

.PHONY: start
start: check-deps ## Start a logging benchmark scenario on the logging cluster.
	@test -n "$(BENCH_NAME)" || (echo "BENCH_NAME variable is not set" ; exit 1)
	@test -n "$(SCENARIO)" || (echo "SCENARIO variable is not set" ; exit 1)
	@echo "## Starting logging benchmark $(BENCH_NAME) with scenario $(SCENARIO) at $(LOGGEN_RATE_MBPS) MB/s"
	LOGGEN_RATE_MBPS=$(LOGGEN_RATE_MBPS) bash ./scripts/bench-start.sh $(BENCH_NAME) $(SCENARIO) $(CLUSTER_NAME)

.PHONY: stop
stop: check-deps ## Stop a logging benchmark scenario on the logging cluster.
	@test -n "$(BENCH_NAME)" || (echo "BENCH_NAME variable is not set" ; exit 1)
	@test -n "$(SCENARIO)" || (echo "SCENARIO variable is not set" ; exit 1)
	@echo "## Stopping logging benchmark $(BENCH_NAME) with scenario $(SCENARIO)"
	bash ./scripts/bench-stop.sh $(BENCH_NAME) $(SCENARIO) $(CLUSTER_NAME)

.PHONY: verify
verify: ## Run Cloud Logging seq accounting and parity verification (pass flags via VERIFY_ARGS or BENCH_NAME).
	cd tools/verify && go run . $(if $(BENCH_NAME),--cluster $(CLUSTER_NAME) --namespace $(BENCH_NAME)) $(VERIFY_ARGS)
