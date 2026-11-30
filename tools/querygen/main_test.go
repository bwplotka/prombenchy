// Copyright (c) prombenchy Authors.
// Licensed under the Apache License 2.0.

package main

import (
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/testutil"
)

func TestQuerierExecute(t *testing.T) {
	fixedNow := time.Unix(1700000000, 0)

	tests := []struct {
		name         string
		qtype        string
		method       string
		statusCode   int
		body         string
		wantPath     string
		wantErr      bool
		wantFailures float64
	}{
		{
			name:         "instant_get_success",
			qtype:        "instant",
			method:       http.MethodGet,
			statusCode:   http.StatusOK,
			body:         `{"status":"success","data":{"resultType":"vector","result":[]}}`,
			wantPath:     "/prometheus/api/v1/query",
			wantErr:      false,
			wantFailures: 0,
		},
		{
			name:         "range_post_success",
			qtype:        "range",
			method:       http.MethodPost,
			statusCode:   http.StatusOK,
			body:         `{"status":"success","data":{"resultType":"matrix","result":[]}}`,
			wantPath:     "/prometheus/api/v1/query_range",
			wantErr:      false,
			wantFailures: 0,
		},
		{
			name:         "http_500_failure",
			qtype:        "instant",
			method:       http.MethodGet,
			statusCode:   http.StatusInternalServerError,
			body:         `internal error`,
			wantPath:     "/prometheus/api/v1/query",
			wantErr:      true,
			wantFailures: 1,
		},
		{
			name:         "api_error_status",
			qtype:        "instant",
			method:       http.MethodGet,
			statusCode:   http.StatusOK,
			body:         `{"status":"error","errorType":"bad_data","error":"parse error"}`,
			wantPath:     "/prometheus/api/v1/query",
			wantErr:      true,
			wantFailures: 1,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var gotPath, gotMethod, gotQuery, gotStep string
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				gotPath = r.URL.Path
				gotMethod = r.Method
				if err := r.ParseForm(); err != nil {
					t.Errorf("parse form: %v", err)
				}
				gotQuery = r.Form.Get("query")
				gotStep = r.Form.Get("step")
				w.WriteHeader(tc.statusCode)
				_, _ = w.Write([]byte(tc.body))
			}))
			t.Cleanup(srv.Close)

			reg := prometheus.NewRegistry()
			m := newMetrics(reg)
			qg := QueryGroup{
				Name:     "test_group",
				Interval: "10s",
				Type:     tc.qtype,
				Start:    "1h",
				End:      "0h",
				Step:     "15s",
				Queries:  []Query{{Expr: "up"}},
			}
			q, err := newQuerier(0, srv.URL+"/prometheus", "clickhouse", tc.method, "", "", srv.Client(), m, qg)
			if err != nil {
				t.Fatalf("newQuerier: %v", err)
			}
			q.nowFn = func() time.Time { return fixedNow }

			err = q.execute(t.Context(), "up")
			if (err != nil) != tc.wantErr {
				t.Fatalf("execute err=%v, wantErr=%v", err, tc.wantErr)
			}
			if gotPath != tc.wantPath {
				t.Errorf("path=%q, want %q", gotPath, tc.wantPath)
			}
			if gotMethod != tc.method {
				t.Errorf("method=%q, want %q", gotMethod, tc.method)
			}
			if gotQuery != "up" {
				t.Errorf("query=%q, want %q", gotQuery, "up")
			}
			if tc.qtype == "range" && gotStep != "15s" {
				t.Errorf("step=%q, want %q", gotStep, "15s")
			}
			if got := testutil.ToFloat64(m.queryCount.WithLabelValues("clickhouse", "test_group", "up", tc.qtype)); got != 1 {
				t.Errorf("queries_total=%v, want 1", got)
			}
			if got := testutil.ToFloat64(m.queryFail.WithLabelValues("clickhouse", "test_group", "up", tc.qtype)); got != tc.wantFailures {
				t.Errorf("failed_queries_total=%v, want %v", got, tc.wantFailures)
			}
		})
	}
}
