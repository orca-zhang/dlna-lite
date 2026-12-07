//go:build linux || darwin

package main

import "github.com/ebitengine/purego"

func openDynamic(path string) (uintptr, error) {
	return purego.Dlopen(path, purego.RTLD_NOW|purego.RTLD_LOCAL)
}

func lookupSymbol(handle uintptr, name string) (uintptr, error) {
	return purego.Dlsym(handle, name)
}

func closeDynamic(handle uintptr) error {
	return purego.Dlclose(handle)
}
