# Build from combined future open-telemetry/otel-arrow optimization branch
# (main f1fe383a1 + PRs #5023, #5024, #5025, #5054, #5055 at
#  bwplotka/otel-arrow@bwplotka/otap-future-combined ea5cfc05e):
#   docker build -f logging/manifests/scenarios/otap-rust/Dockerfile \
#     -t gcr.io/gpe-test-1/otap-df-engine:filelog-gcp-auth-future-v0.3.0 /path/to/otel-arrow
FROM rust:1.96-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
COPY . .

WORKDIR /workspace/rust/otap-dataflow
RUN cargo build --locked --release --features experimental-filelog,gcp-auth --bin df_engine

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /var/lib/otap/state && chown 1000:1000 /var/lib/otap/state && chmod 0700 /var/lib/otap/state
COPY --from=builder /workspace/rust/otap-dataflow/target/release/df_engine /df_engine
USER 1000:1000
ENTRYPOINT ["/df_engine"]
