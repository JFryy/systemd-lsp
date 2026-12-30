package main

import (
	"fmt"
	"io"
	"math/rand/v2"
	"net/http"
	"os"
	"strconv"
	"time"
)

const (
	maxAttempts = 4
	maxWait     = time.Minute
)

type fetchResult struct {
	html string
	err  error
}

type fetcher struct {
	client *http.Client
	sleep  func(time.Duration)
	cache  map[string]fetchResult
}

func newFetcher() *fetcher {
	return &fetcher{
		client: &http.Client{Timeout: 20 * time.Second},
		sleep:  time.Sleep,
		cache:  make(map[string]fetchResult),
	}
}

func (f *fetcher) fetchHTML(url string) (string, error) {
	if cached, ok := f.cache[url]; ok {
		return cached.html, cached.err
	}

	for attempt := 1; ; attempt++ {
		html, retry, after, err := f.request(url)
		if !retry || attempt == maxAttempts || after > maxWait {
			if err != nil {
				err = fmt.Errorf("%s after %d attempt(s): %w", url, attempt, err)
			}
			// Sections sharing a manual also share its retry budget.
			f.cache[url] = fetchResult{html, err}
			return html, err
		}

		backoff := time.Second << attempt
		wait := max(after, backoff+rand.N(backoff/2))
		fmt.Fprintf(os.Stderr, "%s: %v; retrying in %v (%d/%d)\n", url, err, wait, attempt+1, maxAttempts)
		f.sleep(wait)
	}
}

func (f *fetcher) request(url string) (html string, retry bool, after time.Duration, err error) {
	resp, err := f.client.Get(url)
	if err != nil {
		return "", true, 0, err
	}
	defer resp.Body.Close()

	if resp.StatusCode != http.StatusOK {
		switch resp.StatusCode {
		case http.StatusRequestTimeout, http.StatusTooManyRequests, http.StatusInternalServerError,
			http.StatusBadGateway, http.StatusServiceUnavailable, http.StatusGatewayTimeout:
			retry = true
		}
		return "", retry, retryAfter(resp.Header.Get("Retry-After")), fmt.Errorf("HTTP %s", resp.Status)
	}

	content, err := io.ReadAll(resp.Body)
	if err != nil {
		return "", true, 0, err
	}
	return string(content), false, 0, nil
}

func retryAfter(value string) time.Duration {
	if seconds, err := strconv.ParseUint(value, 10, 64); err == nil {
		if seconds > uint64(maxWait/time.Second) {
			return maxWait + time.Second
		}
		return time.Duration(seconds) * time.Second
	}
	if date, err := http.ParseTime(value); err == nil {
		return time.Until(date)
	}
	return 0
}
