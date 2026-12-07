package main

import "syscall"

func openDynamic(path string) (uintptr, error) {
	handle, err := syscall.LoadLibrary(path)
	return uintptr(handle), err
}

func lookupSymbol(handle uintptr, name string) (uintptr, error) {
	return syscall.GetProcAddress(syscall.Handle(handle), name)
}

func closeDynamic(handle uintptr) error {
	return syscall.FreeLibrary(syscall.Handle(handle))
}
