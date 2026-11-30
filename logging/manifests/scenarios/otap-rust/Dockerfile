# Build from open-telemetry/otel-arrow PR #4945 (experimental-filelog + gcp-auth):
#   docker build -f logging/manifests/scenarios/otap-rust/Dockerfile \
#     -t gcr.io/gpe-test-1/otap-df-engine:filelog-gcp-auth-v0.1.0 /path/to/otel-arrow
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
