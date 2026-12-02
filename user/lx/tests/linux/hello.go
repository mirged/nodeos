// An ordinary Go program, built on the host with GOOS=linux GOARCH=amd64
// CGO_ENABLED=0 (scripts/build-linux-tests.sh). Go makes its own system
// calls -- no libc at all -- runs goroutines on several threads, and keeps
// its thread pointer somewhere other than %fs:0, which makes it the harder
// test of NodeOS's raw-syscall path.
package main

import (
	"fmt"
	"os"
	"runtime"
	"sync"
	"time"
)

func main() {
	fmt.Printf("go: hello from an unmodified Go binary (%s)\n", runtime.Version())
	var wg sync.WaitGroup
	var mu sync.Mutex
	total := 0
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func(n int) {
			defer wg.Done()
			for j := 0; j < 1000; j++ {
				mu.Lock()
				total += n
				mu.Unlock()
			}
		}(i)
	}
	wg.Wait()
	fmt.Printf("go: goroutines total=%d\n", total)
	start := time.Now()
	time.Sleep(20 * time.Millisecond)
	fmt.Printf("go: slept >=20ms: %v\n", time.Since(start) >= 20*time.Millisecond)
	if err := os.WriteFile("go-test.txt", []byte("written by go\n"), 0o644); err == nil {
		data, _ := os.ReadFile("go-test.txt")
		os.Remove("go-test.txt")
		fmt.Printf("go: file: %s", data)
	}
	fmt.Println("go: done")
}
