package main

import (
	"log"

	karsttemporal "github.com/karst-data/karst/temporal/go"
)

func main() {
	if err := karsttemporal.RunWorker(); err != nil {
		log.Fatalf("karst-worker failed: %v", err)
	}
}
