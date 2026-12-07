package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"github.com/ebitengine/purego"
)

type library struct {
	handle  uintptr
	startFn func(string, *uint16, *byte, uintptr) uintptr
	stopFn  func(uintptr, *byte, uintptr) int32
}

func openLibrary(path string) (*library, error) {
	handle, err := openDynamic(path)
	if err != nil {
		return nil, err
	}
	lib := &library{handle: handle}
	var version func() uint32
	for _, symbol := range []struct {
		name   string
		target any
	}{
		{"dlna_lite_abi_version", &version},
		{"dlna_lite_start", &lib.startFn},
		{"dlna_lite_stop", &lib.stopFn},
	} {
		address, err := lookupSymbol(handle, symbol.name)
		if err != nil {
			_ = closeDynamic(handle)
			return nil, fmt.Errorf("%s: %w", symbol.name, err)
		}
		purego.RegisterFunc(symbol.target, address)
	}
	if actual := version(); actual != 1 {
		_ = closeDynamic(handle)
		return nil, fmt.Errorf("dlna-lite ABI version %d, expected 1", actual)
	}
	return lib, nil
}

func (lib *library) start(config string) (uintptr, uint16, error) {
	if strings.ContainsRune(config, 0) {
		return 0, 0, errors.New("config path contains NUL")
	}
	var port uint16
	var message [1024]byte
	handle := lib.startFn(config, &port, &message[0], uintptr(len(message)))
	if handle == 0 {
		return 0, 0, abiError(message[:])
	}
	return handle, port, nil
}

func (lib *library) stop(handle uintptr) error {
	var message [1024]byte
	if lib.stopFn(handle, &message[0], uintptr(len(message))) != 0 {
		return abiError(message[:])
	}
	return nil
}

func abiError(buffer []byte) error {
	message, _, _ := bytes.Cut(buffer, []byte{0})
	if len(message) == 0 {
		return errors.New("dlna-lite ABI call failed")
	}
	return errors.New(string(message))
}

func run(ctx context.Context, path string, config string) (err error) {
	lib, err := openLibrary(path)
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, closeDynamic(lib.handle)) }()
	handle, port, err := lib.start(config)
	if err != nil {
		return err
	}
	fmt.Printf("Go started dlna-lite on port %d\n", port)
	<-ctx.Done()
	return lib.stop(handle)
}

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: purego-example <dlna-lite library> <config.toml>")
		os.Exit(2)
	}
	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	err := run(ctx, os.Args[1], os.Args[2])
	cancel()
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
