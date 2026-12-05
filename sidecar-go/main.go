package main

import (
	"bufio"
	"os"
)

// maxLineBytes mirrors MAX_IPC_LINE_BYTES on the Rust side (BLUEPRINT 7D).
const maxLineBytes = 1 * 1024 * 1024

// Phase 0 stub: drain NDJSON from stdin. Real whatsmeow wiring lands in Phase 3.
func main() {
	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 64*1024), maxLineBytes)
	for scanner.Scan() {
		_ = scanner.Text()
	}
}
