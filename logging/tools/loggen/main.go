package main

import (
	"bufio"
	"context"
	"flag"
	"fmt"
	"log"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"sync/atomic"
	"syscall"
	"time"
)

// Realistic GKE containerd CRI payloads matching the mix of JSON, glog, and
// plain text lines parsed by GKE's Fluent Bit pipeline.
var payloadTemplates = []string{
	`{"level":"INFO","severity":"INFO","msg":"handled HTTP request","method":"GET","path":"/api/v1/orders/847291","status":200,"latency_ms":12.4,"service":"checkout","pod":"checkout-7d9f8b4c9-x2k9p","trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","bytes_sent":1482}`,
	`{"level":"INFO","severity":"INFO","msg":"cache lookup hit","cache":"redis-session","key_prefix":"sess:v2","ttl_sec":1800,"service":"auth-proxy","pod":"auth-proxy-5b8d9c7f6-m4n2q","region":"us-central1","attempt":1,"duration_us":420}`,
	`{"level":"WARN","severity":"WARNING","msg":"upstream retry scheduled","upstream":"payments.prod.svc.cluster.local:8080","attempt":2,"backoff_ms":250,"err":"context deadline exceeded","service":"checkout","pod":"checkout-7d9f8b4c9-x2k9p","http_status":504}`,
	`{"level":"ERROR","severity":"ERROR","msg":"failed to commit transaction","db":"orders-primary","code":"40001","retryable":true,"service":"order-writer","pod":"order-writer-6f4c8d9b2-r9t1v","tx_id":"tx-99281736","duration_ms":88.7}`,
	`I1130 16:00:01.123456       1 controller.go:248] Reconciled pod default/checkout-7d9f8b4c9-x2k9p in 4.2ms (generation=12, ready=true, containers=2)`,
	`W1130 16:00:01.234567       1 reflector.go:535] watch of *v1.Endpoints ended with: an error on the server ("unable to decode an event from the watch stream: context canceled") has prevented the request from succeeding`,
	`I1130 16:00:01.345678       1 pod_workers.go:1298] "SyncPod exit" pod="default/order-writer-6f4c8d9b2-r9t1v" podUID="9a8b7c6d-5e4f-3a2b-1c0d-ef1234567890" isTerminal=false`,
	`2026/11/30 16:00:01 [INFO] worker-pool: completed batch job_id=batch-449182 items=256 elapsed=18.3ms queue_depth=4`,
}

func main() {
	outputPath := flag.String("output", "/var/log/bench/workload.log", "Path to append CRI-formatted log lines.")
	rateMBps := flag.Float64("rate-mbps", 5.0, "Target write throughput in MB/s (decimal megabytes per second).")
	maxGB := flag.Float64("max-gb", 100.0, "Maximum file size in GB before pausing writes to protect node disk.")
	listenAddr := flag.String("listen", ":9100", "HTTP listen address for Prometheus metrics.")
	flag.Parse()

	if envRate := os.Getenv("LOGGEN_RATE_MBPS"); envRate != "" {
		if v, err := strconv.ParseFloat(envRate, 64); err == nil && v > 0 {
			*rateMBps = v
		}
	}

	if err := os.MkdirAll(filepath.Dir(*outputPath), 0o755); err != nil {
		log.Fatalf("create output dir: %v", err)
	}
	f, err := os.OpenFile(*outputPath, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		log.Fatalf("open output file: %v", err)
	}
	defer f.Close()

	var linesTotal atomic.Uint64
	var bytesTotal atomic.Uint64
	targetBytesPerSec := *rateMBps * 1_000_000.0
	maxBytes := uint64(*maxGB * 1_000_000_000.0)

	mux := http.NewServeMux()
	mux.HandleFunc("/metrics", func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/plain; version=0.0.4; charset=utf-8")
		fmt.Fprintf(w, "# HELP loggen_lines_total Total log lines written.\n# TYPE loggen_lines_total counter\nloggen_lines_total %d\n", linesTotal.Load())
		fmt.Fprintf(w, "# HELP loggen_bytes_total Total log bytes written.\n# TYPE loggen_bytes_total counter\nloggen_bytes_total %d\n", bytesTotal.Load())
		fmt.Fprintf(w, "# HELP loggen_target_bytes_per_second Configured target write rate in bytes/sec.\n# TYPE loggen_target_bytes_per_second gauge\nloggen_target_bytes_per_second %.0f\n", targetBytesPerSec)
	})
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})

	srv := &http.Server{Addr: *listenAddr, Handler: mux}
	go func() {
		if err := srv.ListenAndServe(); err != nil && err != http.ErrServerClosed {
			log.Printf("metrics server error: %v", err)
		}
	}()

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	log.Printf("loggen starting: output=%s rate=%.2f MB/s max=%.1f GB listen=%s", *outputPath, *rateMBps, *maxGB, *listenAddr)

	// Write in 10ms ticks so burstiness stays low while keeping syscall overhead minimal.
	const tickInterval = 10 * time.Millisecond
	bytesPerTick := targetBytesPerSec * tickInterval.Seconds()
	writer := bufio.NewWriterSize(f, 256*1024)
	ticker := time.NewTicker(tickInterval)
	defer ticker.Stop()

	var seq uint64
	var debt float64
	// Preallocate line buffer to avoid per-line allocations on the hot path.
	buf := make([]byte, 0, 512)
	var tsBuf [64]byte

	for {
		select {
		case <-ctx.Done():
			_ = writer.Flush()
			_ = srv.Close()
			log.Printf("loggen stopped: lines=%d bytes=%d", linesTotal.Load(), bytesTotal.Load())
			return
		case now := <-ticker.C:
			if bytesTotal.Load() >= maxBytes {
				continue
			}
			debt += bytesPerTick
			ts := now.UTC().AppendFormat(tsBuf[:0], time.RFC3339Nano)
			var written int64
			var lines uint64
			for debt >= 1 {
				tmpl := payloadTemplates[seq%uint64(len(payloadTemplates))]
				stream := "stdout"
				if seq%8 == 3 {
					stream = "stderr"
				}
				buf = buf[:0]
				buf = append(buf, ts...)
				buf = append(buf, ' ')
				buf = append(buf, stream...)
				buf = append(buf, " F "...)
				if tmpl[len(tmpl)-1] == '}' {
					buf = append(buf, tmpl[:len(tmpl)-1]...)
					buf = append(buf, `,"seq":`...)
					buf = strconv.AppendUint(buf, seq, 10)
					buf = append(buf, "}\n"...)
				} else {
					buf = append(buf, tmpl...)
					buf = append(buf, " seq="...)
					buf = strconv.AppendUint(buf, seq, 10)
					buf = append(buf, '\n')
				}

				n, err := writer.Write(buf)
				if err != nil {
					log.Fatalf("write log line: %v", err)
				}
				written += int64(n)
				debt -= float64(n)
				seq++
				lines++
			}
			if err := writer.Flush(); err != nil {
				log.Fatalf("flush log file: %v", err)
			}
			linesTotal.Add(lines)
			bytesTotal.Add(uint64(written))
		}
	}
}
