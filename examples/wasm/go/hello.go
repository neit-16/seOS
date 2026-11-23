// A WebAssembly program in Go for seOS. Build:
//
//	tinygo build -target=wasip1 -o hello-go.wasm hello.go
package main

import (
	"fmt"
	"os"
)

func main() {
	fmt.Println("hello from Go on seOS")
	for i, a := range os.Args[1:] {
		fmt.Printf("arg %d: %s\n", i+1, a)
	}
}
