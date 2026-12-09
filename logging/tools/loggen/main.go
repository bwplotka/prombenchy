package main

import (
	"bufio"
	"context"
	"encoding/hex"
	"flag"
	"fmt"
	"log"
	"math/rand/v2"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"sync/atomic"
	"syscall"
	"time"
)

// criPartialSplitBytes matches containerd's default 16 KiB per-line split
// threshold for CRI partial ("P") log frames.
const criPartialSplitBytes = 16 * 1024

var (
	services    = []string{"checkout", "auth-proxy", "order-writer", "inventory", "payments", "catalog", "shipping", "search-api"}
	methods     = []string{"GET", "POST", "PUT", "DELETE", "PATCH"}
	httpPaths   = []string{"/api/v1/orders/", "/api/v2/users/", "/api/v1/cart/", "/api/v1/payments/", "/api/v2/items/", "/api/v1/shipments/"}
	statuses    = []int{200, 200, 200, 201, 204, 400, 404, 429, 500, 503, 504}
	caches      = []string{"redis-session", "memcached-catalog", "redis-ratelimit", "local-lru"}
	regions     = []string{"us-central1", "us-east1", "europe-west1", "asia-east1"}
	errorsList  = []string{"context deadline exceeded", "connection reset by peer", "EOF", "tls handshake timeout", "upstream unavailable", "too many requests"}
	glogFiles   = []string{"controller.go", "reflector.go", "pod_workers.go", "kubelet.go", "scheduler.go", "endpoint_controller.go"}
	k8sKinds    = []string{"*v1.Endpoints", "*v1.Pod", "*v1.Service", "*v1.ConfigMap", "*v1.Node", "*discoveryv1.EndpointSlice"}
	workerPools = []string{"worker-pool", "ingest-worker", "compactor", "notifier", "index-builder", "billing-sync"}
)

type corpusConfig struct {
	multilineEvery uint64
	longLineEvery  uint64
	longLineBytes  int
}

func appendHex(dst []byte, rng *rand.Rand, nBytes int) []byte {
	var raw [16]byte
	for i := 0; i < nBytes; i += 8 {
		v := rng.Uint64()
		for j := 0; j < 8 && i+j < nBytes; j++ {
			raw[i+j] = byte(v >> (8 * j))
		}
	}
	var enc [32]byte
	n := hex.Encode(enc[:], raw[:nBytes])
	return append(dst, enc[:n]...)
}

// appendSingleLinePayload writes a deterministic, realistic-entropy JSON, glog,
// or plain log payload (without trailing newline) into dst so compression
// ratios reflect real production traffic rather than static repeating templates.
func appendSingleLinePayload(dst []byte, rng *rand.Rand, seq uint64, now time.Time) []byte {
	svc := services[rng.IntN(len(services))]
	podHash := rng.Uint64() & 0xfffff
	podSuffix := rng.Uint64() & 0xfffff
	switch seq % 8 {
	case 0:
		dst = append(dst, `{"level":"INFO","severity":"INFO","msg":"handled HTTP request","method":"`...)
		dst = append(dst, methods[rng.IntN(len(methods))]...)
		dst = append(dst, `","path":"`...)
		dst = append(dst, httpPaths[rng.IntN(len(httpPaths))]...)
		dst = strconv.AppendUint(dst, rng.Uint64()%10_000_000, 10)
		dst = append(dst, `?req=`...)
		dst = appendHex(dst, rng, 6)
		dst = append(dst, `","status":`...)
		dst = strconv.AppendInt(dst, int64(statuses[rng.IntN(len(statuses))]), 10)
		dst = append(dst, `,"latency_ms":`...)
		dst = strconv.AppendFloat(dst, float64(rng.IntN(25000))/10.0, 'f', 1, 64)
		dst = append(dst, `,"service":"`...)
		dst = append(dst, svc...)
		dst = append(dst, `","pod":"`...)
		dst = append(dst, svc...)
		dst = append(dst, '-')
		dst = strconv.AppendUint(dst, podHash, 16)
		dst = append(dst, '-')
		dst = strconv.AppendUint(dst, podSuffix, 36)
		dst = append(dst, `","trace_id":"`...)
		dst = appendHex(dst, rng, 16)
		dst = append(dst, `","span_id":"`...)
		dst = appendHex(dst, rng, 8)
		dst = append(dst, `","bytes_sent":`...)
		dst = strconv.AppendInt(dst, int64(128+rng.IntN(65536)), 10)
		dst = append(dst, `,"seq":`...)
		dst = strconv.AppendUint(dst, seq, 10)
		return append(dst, '}')
	case 1:
		dst = append(dst, `{"level":"INFO","severity":"INFO","msg":"cache lookup","cache":"`...)
		dst = append(dst, caches[rng.IntN(len(caches))]...)
		dst = append(dst, `","hit":`...)
		if rng.IntN(4) != 0 {
			dst = append(dst, "true"...)
		} else {
			dst = append(dst, "false"...)
		}
		dst = append(dst, `,"key":"sess:v2:`...)
		dst = appendHex(dst, rng, 12)
		dst = append(dst, `","ttl_sec":`...)
		dst = strconv.AppendInt(dst, int64(60+rng.IntN(7200)), 10)
		dst = append(dst, `,"service":"`...)
		dst = append(dst, svc...)
		dst = append(dst, `","region":"`...)
		dst = append(dst, regions[rng.IntN(len(regions))]...)
		dst = append(dst, `","client_ip":"10.`...)
		dst = strconv.AppendInt(dst, int64(rng.IntN(256)), 10)
		dst = append(dst, '.')
		dst = strconv.AppendInt(dst, int64(rng.IntN(256)), 10)
		dst = append(dst, '.')
		dst = strconv.AppendInt(dst, int64(1+rng.IntN(254)), 10)
		dst = append(dst, `","duration_us":`...)
		dst = strconv.AppendInt(dst, int64(25+rng.IntN(9500)), 10)
		dst = append(dst, `,"seq":`...)
		dst = strconv.AppendUint(dst, seq, 10)
		return append(dst, '}')
	case 2:
		dst = append(dst, `{"level":"WARN","severity":"WARNING","msg":"upstream retry scheduled","upstream":"`...)
		dst = append(dst, services[rng.IntN(len(services))]...)
		dst = append(dst, `.prod.svc.cluster.local:`...)
		dst = strconv.AppendInt(dst, int64(8000+rng.IntN(1000)), 10)
		dst = append(dst, `","attempt":`...)
		dst = strconv.AppendInt(dst, int64(1+rng.IntN(5)), 10)
		dst = append(dst, `,"backoff_ms":`...)
		dst = strconv.AppendInt(dst, int64(50+rng.IntN(4000)), 10)
		dst = append(dst, `,"err":"`...)
		dst = append(dst, errorsList[rng.IntN(len(errorsList))]...)
		dst = append(dst, `","req_id":"`...)
		dst = appendHex(dst, rng, 12)
		dst = append(dst, `","service":"`...)
		dst = append(dst, svc...)
		dst = append(dst, `","http_status":`...)
		dst = strconv.AppendInt(dst, int64(500+rng.IntN(5)), 10)
		dst = append(dst, `,"seq":`...)
		dst = strconv.AppendUint(dst, seq, 10)
		return append(dst, '}')
	case 3:
		dst = append(dst, `{"level":"ERROR","severity":"ERROR","msg":"failed to commit transaction","db":"orders-shard-`...)
		dst = strconv.AppendInt(dst, int64(rng.IntN(32)), 10)
		dst = append(dst, `","code":"`...)
		dst = strconv.AppendInt(dst, int64(40000+rng.IntN(500)), 10)
		dst = append(dst, `","retryable":`...)
		if rng.IntN(2) == 0 {
			dst = append(dst, "true"...)
		} else {
			dst = append(dst, "false"...)
		}
		dst = append(dst, `,"service":"`...)
		dst = append(dst, svc...)
		dst = append(dst, `","tx_id":"tx-`...)
		dst = appendHex(dst, rng, 10)
		dst = append(dst, `","user_id":"u-`...)
		dst = strconv.AppendUint(dst, rng.Uint64()%100_000_000, 10)
		dst = append(dst, `","duration_ms":`...)
		dst = strconv.AppendFloat(dst, float64(rng.IntN(50000))/10.0, 'f', 1, 64)
		dst = append(dst, `,"seq":`...)
		dst = strconv.AppendUint(dst, seq, 10)
		return append(dst, '}')
	case 4:
		dst = append(dst, 'I')
		dst = now.UTC().AppendFormat(dst, "0102 15:04:05.000000")
		dst = append(dst, "       1 "...)
		dst = append(dst, glogFiles[rng.IntN(len(glogFiles))]...)
		dst = append(dst, ':')
		dst = strconv.AppendInt(dst, int64(10+rng.IntN(1800)), 10)
		dst = append(dst, "] Reconciled pod default/"...)
		dst = append(dst, svc...)
		dst = append(dst, '-')
		dst = strconv.AppendUint(dst, podHash, 16)
		dst = append(dst, '-')
		dst = strconv.AppendUint(dst, podSuffix, 36)
		dst = append(dst, " in "...)
		dst = strconv.AppendFloat(dst, float64(rng.IntN(5000))/10.0, 'f', 1, 64)
		dst = append(dst, "ms (generation="...)
		dst = strconv.AppendInt(dst, int64(1+rng.IntN(999)), 10)
		dst = append(dst, ", rv="...)
		dst = strconv.AppendUint(dst, rng.Uint64()%999_999_999, 10)
		dst = append(dst, ") seq="...)
		return strconv.AppendUint(dst, seq, 10)
	case 5:
		dst = append(dst, 'W')
		dst = now.UTC().AppendFormat(dst, "0102 15:04:05.000000")
		dst = append(dst, "       1 reflector.go:"...)
		dst = strconv.AppendInt(dst, int64(200+rng.IntN(600)), 10)
		dst = append(dst, "] watch of "...)
		dst = append(dst, k8sKinds[rng.IntN(len(k8sKinds))]...)
		dst = append(dst, " ended with: "...)
		dst = append(dst, errorsList[rng.IntN(len(errorsList))]...)
		dst = append(dst, " (rv="...)
		dst = strconv.AppendUint(dst, rng.Uint64()%999_999_999, 10)
		dst = append(dst, ", watch_id="...)
		dst = appendHex(dst, rng, 8)
		dst = append(dst, ") seq="...)
		return strconv.AppendUint(dst, seq, 10)
	case 6:
		dst = append(dst, 'I')
		dst = now.UTC().AppendFormat(dst, "0102 15:04:05.000000")
		dst = append(dst, "       1 pod_workers.go:"...)
		dst = strconv.AppendInt(dst, int64(800+rng.IntN(900)), 10)
		dst = append(dst, `] "SyncPod exit" pod="ns-`...)
		dst = strconv.AppendInt(dst, int64(rng.IntN(64)), 10)
		dst = append(dst, '/')
		dst = append(dst, svc...)
		dst = append(dst, '-')
		dst = strconv.AppendUint(dst, podHash, 16)
		dst = append(dst, `" podUID="`...)
		dst = appendHex(dst, rng, 16)
		dst = append(dst, `" durationMs=`...)
		dst = strconv.AppendInt(dst, int64(1+rng.IntN(4000)), 10)
		dst = append(dst, " seq="...)
		return strconv.AppendUint(dst, seq, 10)
	default:
		dst = now.UTC().AppendFormat(dst, "2006/01/02 15:04:05")
		dst = append(dst, " [INFO] "...)
		dst = append(dst, workerPools[rng.IntN(len(workerPools))]...)
		dst = append(dst, ": completed batch job_id=batch-"...)
		dst = appendHex(dst, rng, 8)
		dst = append(dst, " items="...)
		dst = strconv.AppendInt(dst, int64(16+rng.IntN(4096)), 10)
		dst = append(dst, " elapsed="...)
		dst = strconv.AppendFloat(dst, float64(rng.IntN(10000))/10.0, 'f', 1, 64)
		dst = append(dst, "ms queue_depth="...)
		dst = strconv.AppendInt(dst, int64(rng.IntN(512)), 10)
		dst = append(dst, " shard="...)
		dst = strconv.AppendInt(dst, int64(rng.IntN(64)), 10)
		dst = append(dst, " seq="...)
		return strconv.AppendUint(dst, seq, 10)
	}
}

func appendCRIFrame(dst, ts []byte, stream string, tag byte, payload []byte) []byte {
	dst = append(dst, ts...)
	dst = append(dst, ' ')
	dst = append(dst, stream...)
	dst = append(dst, ' ', tag, ' ')
	dst = append(dst, payload...)
	return append(dst, '\n')
}

// appendMultilineCRI appends a realistic Go, Java, or Python stack trace as
// consecutive containerd CRI "F" frames so collectors exercise multiline joining.
func appendMultilineCRI(dst, ts []byte, rng *rand.Rand, seq uint64, lineBuf []byte) ([]byte, uint64) {
	svc := services[rng.IntN(len(services))]
	errMsg := errorsList[rng.IntN(len(errorsList))]
	reqID := appendHex(lineBuf[:0], rng, 8)
	reqIDStr := string(reqID)
	var lines [6]string
	var nLines int

	switch (seq / 50) % 3 {
	case 0: // Go panic + stack trace (matches Fluent Bit's built-in `go` multiline parser).
		goroutineID := 10 + rng.IntN(900)
		lines[0] = fmt.Sprintf("panic: %s handling %s req=%s seq=%d", errMsg, svc, reqIDStr, seq)
		lines[1] = fmt.Sprintf("goroutine %d [running]:", goroutineID)
		lines[2] = fmt.Sprintf("main.handleOrder(0xc000%06x, 0x%x)", rng.Uint64()&0xffffff, 16+rng.IntN(512))
		lines[3] = fmt.Sprintf("\t/workspace/cmd/%s/handler.go:%d +0x%x", svc, 40+rng.IntN(400), 16+rng.IntN(512))
		lines[4] = fmt.Sprintf("net/http.HandlerFunc.ServeHTTP(0xc000%06x, {0x123456, 0xc000%06x})", rng.Uint64()&0xffffff, rng.Uint64()&0xffffff)
		lines[5] = fmt.Sprintf("\t/usr/local/go/src/net/http/server.go:%d +0x2e", 2100+rng.IntN(200))
		nLines = 6
	case 1: // Java exception stack trace (matches `java` multiline parser).
		lines[0] = fmt.Sprintf("java.lang.IllegalStateException: %s in %s req=%s seq=%d", errMsg, svc, reqIDStr, seq)
		lines[1] = fmt.Sprintf("\tat com.example.%s.OrderService.commit(OrderService.java:%d)", svc, 80+rng.IntN(300))
		lines[2] = fmt.Sprintf("\tat com.example.%s.HttpHandler.handle(HttpHandler.java:%d)", svc, 30+rng.IntN(200))
		lines[3] = fmt.Sprintf("Caused by: java.io.IOException: shard-%d timeout", rng.IntN(32))
		lines[4] = fmt.Sprintf("\tat com.example.storage.Client.write(Client.java:%d)", 100+rng.IntN(500))
		nLines = 5
	default: // Python traceback (matches `python` multiline parser).
		lines[0] = fmt.Sprintf("Traceback (most recent call last): # service=%s req=%s seq=%d", svc, reqIDStr, seq)
		lines[1] = fmt.Sprintf(`  File "/app/%s/worker.py", line %d, in process_batch`, svc, 20+rng.IntN(250))
		lines[2] = "    result = client.flush(batch, timeout=5.0)"
		lines[3] = fmt.Sprintf(`  File "/app/common/rpc.py", line %d, in flush`, 50+rng.IntN(180))
		lines[4] = fmt.Sprintf("RuntimeError: %s (req=%s)", errMsg, reqIDStr)
		nLines = 5
	}

	for i := range nLines {
		dst = appendCRIFrame(dst, ts, "stderr", 'F', []byte(lines[i]))
	}
	return dst, uint64(nLines)
}

// appendLongLineCRI writes a >16 KiB JSON log payload split across containerd
// CRI partial ("P", 16 KiB) chunks and a terminating full ("F") chunk.
func appendLongLineCRI(dst, ts []byte, rng *rand.Rand, seq uint64, targetBytes int, payloadBuf []byte) ([]byte, uint64) {
	if targetBytes <= criPartialSplitBytes {
		targetBytes = criPartialSplitBytes + 4096
	}
	svc := services[rng.IntN(len(services))]
	p := payloadBuf[:0]
	p = append(p, `{"level":"INFO","severity":"INFO","msg":"large audit payload","service":"`...)
	p = append(p, svc...)
	p = append(p, `","seq":`...)
	p = strconv.AppendUint(p, seq, 10)
	p = append(p, `,"blob":"`...)
	// Fill with deterministic high-entropy hex segments so compression and
	// partial-line reassembly behave realistically.
	for len(p)+40 < targetBytes {
		p = appendHex(p, rng, 16)
	}
	p = append(p, `"}`...)

	var physicalLines uint64
	for len(p) > criPartialSplitBytes {
		dst = appendCRIFrame(dst, ts, "stdout", 'P', p[:criPartialSplitBytes])
		p = p[criPartialSplitBytes:]
		physicalLines++
	}
	dst = appendCRIFrame(dst, ts, "stdout", 'F', p)
	physicalLines++
	return dst, physicalLines
}

// appendRecordCRI appends one logical log record (which may span multiple CRI
// lines for stack traces or >16 KiB partial chunks) into dst, returning the
// updated slice and physical CRI line count.
func appendRecordCRI(dst, ts, scratch []byte, rng *rand.Rand, seq uint64, now time.Time, cfg corpusConfig) ([]byte, uint64) {
	if cfg.longLineEvery > 0 && seq > 0 && seq%cfg.longLineEvery == 0 {
		return appendLongLineCRI(dst, ts, rng, seq, cfg.longLineBytes, scratch)
	}
	if cfg.multilineEvery > 0 && seq > 0 && seq%cfg.multilineEvery == 0 {
		return appendMultilineCRI(dst, ts, rng, seq, scratch)
	}

	stream := "stdout"
	if seq%8 == 3 {
		stream = "stderr"
	}
	payload := appendSingleLinePayload(scratch[:0], rng, seq, now)
	return appendCRIFrame(dst, ts, stream, 'F', payload), 1
}

func main() {
	outputPath := flag.String("output", "/var/log/bench/workload.log", "Path to append CRI-formatted log lines.")
	rateMBps := flag.Float64("rate-mbps", 5.0, "Target write throughput in MB/s (decimal megabytes per second).")
	maxGB := flag.Float64("max-gb", 100.0, "Maximum file size in GB before pausing writes to protect node disk.")
	listenAddr := flag.String("listen", ":9100", "HTTP listen address for Prometheus metrics.")
	multilineEvery := flag.Uint64("multiline-every", 50, "Emit a multi-line Go/Java/Python stack trace every N logical records (0 disables).")
	longLineEvery := flag.Uint64("long-line-every", 200, "Emit a >16 KiB CRI P/F split JSON record every N logical records (0 disables).")
	longLineBytes := flag.Int("long-line-bytes", 20*1024, "Target payload size in bytes for >16 KiB CRI P/F split records.")
	flag.Parse()

	if envRate := os.Getenv("LOGGEN_RATE_MBPS"); envRate != "" {
		if v, err := strconv.ParseFloat(envRate, 64); err == nil && v > 0 {
			*rateMBps = v
		}
	}

	cfg := corpusConfig{
		multilineEvery: *multilineEvery,
		longLineEvery:  *longLineEvery,
		longLineBytes:  *longLineBytes,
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
	var recordsTotal atomic.Uint64
	var bytesTotal atomic.Uint64
	targetBytesPerSec := *rateMBps * 1_000_000.0
	maxBytes := uint64(*maxGB * 1_000_000_000.0)

	mux := http.NewServeMux()
	mux.HandleFunc("/metrics", func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/plain; version=0.0.4; charset=utf-8")
		fmt.Fprintf(w, "# HELP loggen_lines_total Total physical CRI log lines written.\n# TYPE loggen_lines_total counter\nloggen_lines_total %d\n", linesTotal.Load())
		fmt.Fprintf(w, "# HELP loggen_records_total Total logical log records written (one per seq).\n# TYPE loggen_records_total counter\nloggen_records_total %d\n", recordsTotal.Load())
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

	log.Printf("loggen starting: output=%s rate=%.2f MB/s max=%.1f GB multiline_every=%d long_line_every=%d listen=%s",
		*outputPath, *rateMBps, *maxGB, cfg.multilineEvery, cfg.longLineEvery, *listenAddr)

	// Write in 10ms ticks so burstiness stays low while keeping syscall overhead minimal.
	const tickInterval = 10 * time.Millisecond
	bytesPerTick := targetBytesPerSec * tickInterval.Seconds()
	writer := bufio.NewWriterSize(f, 256*1024)
	ticker := time.NewTicker(tickInterval)
	defer ticker.Stop()

	var seq uint64
	var debt float64
	// Fixed-seed PRNG ensures every benchmark scenario receives the exact same
	// high-entropy byte stream for fair compression and parser comparisons.
	rng := rand.New(rand.NewPCG(42, 1337))
	// Preallocate reusable buffers to avoid per-line allocations on the hot path.
	buf := make([]byte, 0, max(cfg.longLineBytes+1024, 4096))
	scratch := make([]byte, 0, max(cfg.longLineBytes+256, 1024))
	var tsBuf [64]byte

	for {
		select {
		case <-ctx.Done():
			_ = writer.Flush()
			_ = srv.Close()
			log.Printf("loggen stopped: records=%d lines=%d bytes=%d", recordsTotal.Load(), linesTotal.Load(), bytesTotal.Load())
			return
		case now := <-ticker.C:
			if bytesTotal.Load() >= maxBytes {
				continue
			}
			debt += bytesPerTick
			ts := now.UTC().AppendFormat(tsBuf[:0], time.RFC3339Nano)
			var written int64
			var lines uint64
			var recs uint64
			for debt >= 1 {
				buf, nLines := appendRecordCRI(buf[:0], ts, scratch[:0], rng, seq, now, cfg)
				n, err := writer.Write(buf)
				if err != nil {
					log.Fatalf("write log line: %v", err)
				}
				written += int64(n)
				debt -= float64(n)
				seq++
				recs++
				lines += nLines
			}
			if err := writer.Flush(); err != nil {
				log.Fatalf("flush log file: %v", err)
			}
			recordsTotal.Add(recs)
			linesTotal.Add(lines)
			bytesTotal.Add(uint64(written))
		}
	}
}
