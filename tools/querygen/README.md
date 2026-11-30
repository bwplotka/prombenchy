# querygen

PromQL query load generator adapted from Prometheus `prombench`'s [`load-generator`](https://github.com/prometheus/test-infra/tree/master/tools/load-generator) for single-target benchmarks in `prombenchy`.

It reads the same `querier.groups` YAML format as `prombench`'s `8_loadgen.yaml`, runs each query group on its configured interval against any Prometheus HTTP API v1 base URL (such as monolith Prometheus at `http://prometheus:9090` or ClickHouse's `prometheus_api_v1` handler at `http://clickhouse:8123/prometheus`), validates the JSON `"status": "success"` envelope, and exposes Prometheus metrics on `:8080/metrics`:

- `loadgen_query_duration_seconds`
- `loadgen_queries_total`
- `loadgen_failed_queries_total`
- `loadgen_query_response_bytes_total`

## Build & Push

```bash
cd tools/querygen
docker build -t gcr.io/gpe-test-1/prombenchy-querygen:v0.1.0 .
docker push gcr.io/gpe-test-1/prombenchy-querygen:v0.1.0
```
