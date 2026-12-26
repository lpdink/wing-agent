//go:build !darwin

package storage

import "os"

func syncAppendHistory(file *os.File) error {
	return file.Sync()
}

func syncAppendWitness(file *os.File) error {
	return file.Sync()
}
