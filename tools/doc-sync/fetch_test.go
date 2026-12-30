package main

import (
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestRejectEmptyManual(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		fmt.Fprint(w, "<html>Temporarily unavailable</html>")
	}))
	defer server.Close()

	if _, _, err := newFetcher().loadManual(server.URL, systemdBackend, ""); err == nil {
		t.Fatal("accepted an error page as a shared manual")
	}
}

func TestFetchRetriesAndCaches(t *testing.T) {
	var requests atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch requests.Add(1) {
		case 1:
			w.Header().Set("Retry-After", "10")
			w.WriteHeader(http.StatusTooManyRequests)
		case 2:
			w.WriteHeader(http.StatusServiceUnavailable)
		case 3:
			w.Header().Set("Content-Length", "100")
			fmt.Fprint(w, "truncated")
		default:
			fmt.Fprint(w, "manual")
		}
	}))
	defer server.Close()

	f := newFetcher()
	var waits []time.Duration
	f.sleep = func(d time.Duration) { waits = append(waits, d) }
	for range 7 {
		html, err := f.fetchHTML(server.URL)
		if err != nil || html != "manual" {
			t.Fatalf("got %q, %v", html, err)
		}
	}
	if requests.Load() != 4 || len(waits) != 3 || waits[0] != 10*time.Second ||
		waits[1] < 4*time.Second || waits[1] >= 6*time.Second || waits[2] < 8*time.Second || waits[2] >= 12*time.Second {
		t.Fatalf("got %d requests, delays %v", requests.Load(), waits)
	}
}

func TestFetchFailureBudget(t *testing.T) {
	for _, tc := range []struct {
		status int
		after  string
		want   int32
	}{
		{429, "", 4},
		{503, "invalid", 4},
		{429, "120", 1},
		{429, time.Now().Add(time.Hour).UTC().Format(http.TimeFormat), 1},
		{404, "", 1},
	} {
		t.Run(fmt.Sprintf("%d/%s", tc.status, tc.after), func(t *testing.T) {
			var requests atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				requests.Add(1)
				w.Header().Set("Retry-After", tc.after)
				w.WriteHeader(tc.status)
			}))
			defer server.Close()
			f := newFetcher()
			f.sleep = func(time.Duration) {}
			for range 7 {
				if _, err := f.fetchHTML(server.URL); err == nil || !strings.Contains(err.Error(), http.StatusText(tc.status)) {
					t.Fatalf("unexpected error: %v", err)
				}
			}
			if got := requests.Load(); got != tc.want {
				t.Fatalf("got %d requests, want %d", got, tc.want)
			}
		})
	}
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (fn roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return fn(r) }

func TestFetchConfiguredManualsOnce(t *testing.T) {
	f := newFetcher()
	seen := make(map[string]bool)
	f.client.Transport = roundTripFunc(func(r *http.Request) (*http.Response, error) {
		url := r.URL.String()
		if seen[url] {
			t.Errorf("duplicate fetch: %s", url)
		}
		seen[url] = true
		return &http.Response{StatusCode: http.StatusOK, Body: io.NopCloser(strings.NewReader(url))}, nil
	})
	check := func(url string) {
		t.Helper()
		if html, err := f.fetchHTML(url); err != nil || html != url {
			t.Fatalf("%s: got %q, %v", url, html, err)
		}
	}
	for _, page := range config.Pages {
		check(page.URL)
		for _, name := range config.SharedIncludes[page.Name] {
			check(config.SharedPages[name])
		}
	}
	t.Logf("%d sections fetched from %d URLs", len(config.Pages), len(seen))
}
