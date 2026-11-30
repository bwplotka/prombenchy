// Copyright (c) prombenchy Authors.
// Licensed under the Apache License 2.0.

// Package main implements a PromQL query load generator compatible with the
// prombench 8_loadgen.yaml configuration format, targeting any Prometheus HTTP
// API v1 endpoint (such as monolith Prometheus or ClickHouse's prometheus_api_v1).
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/promhttp"
	"github.com/prometheus/common/model"
	"gopkg.in/yaml.v3"
)

type Config struct {
	Querier struct {
		Groups []QueryGroup `yaml:"groups"`
	} `yaml:"querier"`
}

type QueryGroup struct {
	Name     string  `yaml:"name"`
	Interval string  `yaml:"interval"`
	Queries  []Query `yaml:"queries"`
	Type     string  `yaml:"type,omitempty"`
	Start    string  `yaml:"start,omitempty"`
	End      string  `yaml:"end,omitempty"`
	Step     string  `yaml:"step,omitempty"`
}

type Query struct {
	Expr string `yaml:"expr"`
}

type apiResponse struct {
	Status    string `json:"status"`
	ErrorType string `json:"errorType"`
	Error     string `json:"error"`
}

type metrics struct {
	queryDuration *prometheus.HistogramVec
	queryCount    *prometheus.CounterVec
	queryFail     *prometheus.CounterVec
	responseBytes *prometheus.CounterVec
}

func newMetrics(reg prometheus.Registerer) *metrics {
	m := &metrics{
		queryDuration: prometheus.NewHistogramVec(
			prometheus.HistogramOpts{
				Namespace: "loadgen",
				Name:      "query_duration_seconds",
				Help:      "Query duration in seconds.",
				Buckets:   []float64{0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60},
			},
			[]string{"target", "group", "expr", "type"},
		),
		queryCount: prometheus.NewCounterVec(
			prometheus.CounterOpts{
				Namespace: "loadgen",
				Name:      "queries_total",
				Help:      "Total number of queries executed.",
			},
			[]string{"target", "group", "expr", "type"},
		),
		queryFail: prometheus.NewCounterVec(
			prometheus.CounterOpts{
				Namespace: "loadgen",
				Name:      "failed_queries_total",
				Help:      "Total number of failed queries.",
			},
			[]string{"target", "group", "expr", "type"},
		),
		responseBytes: prometheus.NewCounterVec(
			prometheus.CounterOpts{
				Namespace: "loadgen",
				Name:      "query_response_bytes_total",
				Help:      "Total HTTP response payload bytes returned by queries.",
			},
			[]string{"target", "group", "expr", "type"},
		),
	}
	reg.MustRegister(m.queryDuration, m.queryCount, m.queryFail, m.responseBytes)
	return m
}

type querier struct {
	targetName string
	name       string
	groupID    int
	interval   time.Duration
	queries    []Query
	qtype      string
	start      time.Duration
	end        time.Duration
	step       string
	endpoint   string
	method     string
	user       string
	password   string
	client     *http.Client
	metrics    *metrics
	nowFn      func() time.Time
}

func newQuerier(
	groupID int,
	targetURL, targetName, method, user, password string,
	client *http.Client,
	m *metrics,
	qg QueryGroup,
) (*querier, error) {
	qtype := qg.Type
	if qtype == "" {
		qtype = "instant"
	}
	if qtype != "instant" && qtype != "range" {
		return nil, fmt.Errorf("group %q: unsupported query type %q", qg.Name, qtype)
	}

	interval, err := parseDuration(qg.Interval)
	if err != nil || interval <= 0 {
		return nil, fmt.Errorf("group %q: invalid interval %q: %w", qg.Name, qg.Interval, err)
	}
	start, err := parseDuration(qg.Start)
	if err != nil {
		return nil, fmt.Errorf("group %q: invalid start %q: %w", qg.Name, qg.Start, err)
	}
	end, err := parseDuration(qg.End)
	if err != nil {
		return nil, fmt.Errorf("group %q: invalid end %q: %w", qg.Name, qg.End, err)
	}

	base := strings.TrimRight(targetURL, "/")
	endpoint := base + "/api/v1/query"
	if qtype == "range" {
		endpoint = base + "/api/v1/query_range"
		if qg.Step == "" {
			return nil, fmt.Errorf("group %q: range query requires step", qg.Name)
		}
	}

	return &querier{
		targetName: targetName,
		name:       qg.Name,
		groupID:    groupID,
		interval:   interval,
		queries:    qg.Queries,
		qtype:      qtype,
		start:      start,
		end:        end,
		step:       qg.Step,
		endpoint:   endpoint,
		method:     strings.ToUpper(method),
		user:       user,
		password:   password,
		client:     client,
		metrics:    m,
		nowFn:      time.Now,
	}, nil
}

func (q *querier) run(ctx context.Context, warmup time.Duration) {
	log.Printf("Running querier group=%s target=%s type=%s interval=%s endpoint=%s", q.name, q.targetName, q.qtype, q.interval, q.endpoint)
	if warmup > 0 {
		select {
		case <-ctx.Done():
			return
		case <-time.After(warmup):
		}
	}

	for {
		iterStart := time.Now()
		for _, qry := range q.queries {
			if ctx.Err() != nil {
				return
			}
			q.execute(ctx, qry.Expr)
		}

		wait := q.interval - time.Since(iterStart)
		if wait > 0 {
			select {
			case <-ctx.Done():
				return
			case <-time.After(wait):
			}
		}
	}
}

func (q *querier) execute(ctx context.Context, expr string) error {
	q.metrics.queryCount.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
	start := time.Now()

	params := url.Values{}
	params.Set("query", expr)
	if q.qtype == "range" {
		now := q.nowFn()
		params.Set("start", fmt.Sprintf("%d", now.Add(-q.start).Unix()))
		params.Set("end", fmt.Sprintf("%d", now.Add(-q.end).Unix()))
		params.Set("step", q.step)
	}

	var (
		req *http.Request
		err error
	)
	if q.method == http.MethodPost {
		req, err = http.NewRequestWithContext(ctx, http.MethodPost, q.endpoint, strings.NewReader(params.Encode()))
		if err == nil {
			req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		}
	} else {
		req, err = http.NewRequestWithContext(ctx, http.MethodGet, q.endpoint+"?"+params.Encode(), nil)
	}
	if err != nil {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		log.Printf("group=%s expr=%q: build request: %v", q.name, expr, err)
		return err
	}
	if q.user != "" || q.password != "" {
		req.SetBasicAuth(q.user, q.password)
	}

	resp, err := q.client.Do(req)
	if err != nil {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		log.Printf("group=%s expr=%q: http error: %v", q.name, expr, err)
		return err
	}
	defer resp.Body.Close()

	body, readErr := io.ReadAll(resp.Body)
	duration := time.Since(start)
	q.metrics.queryDuration.WithLabelValues(q.targetName, q.name, expr, q.qtype).Observe(duration.Seconds())
	q.metrics.responseBytes.WithLabelValues(q.targetName, q.name, expr, q.qtype).Add(float64(len(body)))

	if readErr != nil {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		log.Printf("group=%s expr=%q: read body: %v", q.name, expr, readErr)
		return readErr
	}

	if resp.StatusCode != http.StatusOK {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		err := fmt.Errorf("status=%d body=%s", resp.StatusCode, truncate(string(body), 200))
		log.Printf("group=%s expr=%q: %v", q.name, expr, err)
		return err
	}

	var envelope apiResponse
	if err := json.Unmarshal(body, &envelope); err != nil {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		log.Printf("group=%s expr=%q: decode response: %v", q.name, expr, err)
		return err
	}
	if envelope.Status != "success" {
		q.metrics.queryFail.WithLabelValues(q.targetName, q.name, expr, q.qtype).Inc()
		err := fmt.Errorf("api status=%q errorType=%q error=%q", envelope.Status, envelope.ErrorType, envelope.Error)
		log.Printf("group=%s expr=%q: %v", q.name, expr, err)
		return err
	}

	log.Printf("group=%s target=%s type=%s expr=%q status=200 bytes=%d duration=%.3fs", q.name, q.targetName, q.qtype, expr, len(body), duration.Seconds())
	return nil
}

func parseDuration(s string) (time.Duration, error) {
	if s == "" {
		return 0, nil
	}
	d, err := model.ParseDuration(s)
	if err != nil {
		return 0, err
	}
	return time.Duration(d), nil
}

func truncate(s string, max int) string {
	s = strings.TrimSpace(s)
	if len(s) <= max {
		return s
	}
	return s[:max] + "..."
}

func loadConfig(path string) (Config, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return Config{}, err
	}
	var cfg Config
	if err := yaml.Unmarshal(raw, &cfg); err != nil {
		return Config{}, err
	}
	if len(cfg.Querier.Groups) == 0 {
		return Config{}, errors.New("querier.groups is empty")
	}
	return cfg, nil
}

func main() {
	var (
		configPath    = flag.String("config", "/etc/loadgen/config.yaml", "Path to loadgen YAML config.")
		targetURL     = flag.String("target-url", "http://prometheus:9090", "Base URL of the Prometheus API server (without /api/v1).")
		targetName    = flag.String("target-name", "prometheus", "Label value for the target label in exposed metrics.")
		httpMethod    = flag.String("http-method", http.MethodGet, "HTTP method for PromQL requests (GET or POST).")
		basicAuthUser = flag.String("basic-auth-user", os.Getenv("QUERYGEN_BASIC_AUTH_USER"), "Optional HTTP Basic Auth username.")
		basicAuthPass = flag.String("basic-auth-password", os.Getenv("QUERYGEN_BASIC_AUTH_PASSWORD"), "Optional HTTP Basic Auth password.")
		warmup        = flag.Duration("warmup", 20*time.Second, "Initial delay before running query loops.")
		timeout       = flag.Duration("timeout", 60*time.Second, "Per-query HTTP request timeout.")
		listenAddr    = flag.String("listen-address", ":8080", "Address to expose Prometheus metrics on.")
	)
	flag.Parse()

	cfg, err := loadConfig(*configPath)
	if err != nil {
		log.Fatalf("load config %q: %v", *configPath, err)
	}

	reg := prometheus.NewRegistry()
	m := newMetrics(reg)
	client := &http.Client{Timeout: *timeout}

	queriers := make([]*querier, 0, len(cfg.Querier.Groups))
	for i, group := range cfg.Querier.Groups {
		q, err := newQuerier(i, *targetURL, *targetName, *httpMethod, *basicAuthUser, *basicAuthPass, client, m, group)
		if err != nil {
			log.Fatalf("init querier: %v", err)
		}
		queriers = append(queriers, q)
	}

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	mux := http.NewServeMux()
	mux.Handle("/metrics", promhttp.HandlerFor(reg, promhttp.HandlerOpts{}))
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	})
	srv := &http.Server{Addr: *listenAddr, Handler: mux}
	go func() {
		log.Printf("Serving metrics on %s/metrics", *listenAddr)
		if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			log.Fatalf("http server: %v", err)
		}
	}()

	var wg sync.WaitGroup
	for _, q := range queriers {
		wg.Add(1)
		go func(q *querier) {
			defer wg.Done()
			q.run(ctx, *warmup)
		}(q)
	}

	<-ctx.Done()
	log.Println("Shutting down...")
	wg.Wait()
	shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	_ = srv.Shutdown(shutdownCtx)
}
