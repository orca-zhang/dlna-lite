package main

import (
	"bytes"
	"fmt"
	"image"
	"image/png"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestLifecycle(t *testing.T) {
	path := os.Getenv("DLNA_LITE_LIBRARY")
	if path == "" {
		t.Skip("set DLNA_LITE_LIBRARY to the native shared library")
	}
	lib, err := openLibrary(path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := closeDynamic(lib.handle); err != nil {
			t.Error(err)
		}
	})
	root := filepath.Join(t.TempDir(), "媒体")
	if err := os.MkdirAll(filepath.Join(root, "media"), 0o700); err != nil {
		t.Fatal(err)
	}
	var photo bytes.Buffer
	if err := png.Encode(&photo, image.NewRGBA(image.Rect(0, 0, 1, 1))); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "media", "image.png"), photo.Bytes(), 0o600); err != nil {
		t.Fatal(err)
	}
	config := filepath.Join(root, "dlna.toml")
	writeConfig := func(port uint16) {
		t.Helper()
		text := fmt.Sprintf("[server]\nbind = \"127.0.0.1:%d\"\nssdp = false\n[library]\nroots = [\"media\"]\n", port)
		if err := os.WriteFile(config, []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if _, _, err := lib.start(config); err == nil {
		t.Fatal("starting with a missing config succeeded")
	}
	writeConfig(0)
	handle, port, err := lib.start(config)
	if err != nil || handle == 0 || port == 0 {
		t.Fatalf("start: handle=%d port=%d error=%v", handle, port, err)
	}
	t.Cleanup(func() {
		if handle != 0 {
			if err := lib.stop(handle); err != nil {
				t.Error(err)
			}
		}
	})
	client := &http.Client{Timeout: 2 * time.Second}
	t.Cleanup(client.CloseIdleConnections)
	url := fmt.Sprintf("http://127.0.0.1:%d", port)
	device, err := client.Get(url + "/device.xml")
	if err != nil {
		t.Fatal(err)
	}
	device.Body.Close()
	if device.StatusCode != http.StatusOK {
		t.Fatalf("device description: %s", device.Status)
	}
	writeConfig(port)
	if other, _, err := lib.start(config); err == nil {
		_ = lib.stop(other)
		t.Fatal("starting on an occupied port succeeded")
	}
	checkMedia := func(wait time.Duration) {
		t.Helper()
		deadline := time.Now().Add(wait)
		for {
			req, err := http.NewRequest(http.MethodGet, url+"/media/1", nil)
			if err != nil {
				t.Fatal(err)
			}
			req.Header.Set("Range", "bytes=0-7")
			reply, err := client.Do(req)
			if err != nil {
				t.Fatal(err)
			}
			data, err := io.ReadAll(reply.Body)
			reply.Body.Close()
			if err == nil && reply.StatusCode == http.StatusPartialContent && bytes.Equal(data, photo.Bytes()[:8]) {
				return
			}
			if reply.StatusCode != http.StatusNotFound || !time.Now().Before(deadline) {
				t.Fatalf("media Range: %s, bytes=%x, error=%v", reply.Status, data, err)
			}
			time.Sleep(25 * time.Millisecond)
		}
	}
	checkMedia(5 * time.Second)
	client.CloseIdleConnections()
	err = lib.stop(handle)
	handle = 0
	if err != nil {
		t.Fatal(err)
	}
	var rebound uint16
	handle, rebound, err = lib.start(config)
	if err != nil || rebound != port {
		t.Fatalf("restart: port=%d, expected=%d, error=%v", rebound, port, err)
	}
	checkMedia(0)
}
