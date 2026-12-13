// `gowork <file>`: Go's standard library (TinyGo) over a text file: word counts
// with a regular expression, a sort, SHA-256, JSON, gzip; prints what it found.
package main

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"os"
	"regexp"
	"sort"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: gowork <file>")
		os.Exit(2)
	}
	data, err := os.ReadFile(os.Args[1])
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
	counts := map[string]int{}
	for _, w := range regexp.MustCompile(`[a-z]{4,}`).FindAll(data, -1) {
		counts[string(w)]++
	}
	type kv struct {
		Word  string `json:"word"`
		Count int    `json:"count"`
	}
	var list []kv
	for w, c := range counts {
		list = append(list, kv{w, c})
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].Count != list[j].Count {
			return list[i].Count > list[j].Count
		}
		return list[i].Word < list[j].Word
	})
	top, _ := json.Marshal(list[:10])
	var gz bytes.Buffer
	z, _ := gzip.NewWriterLevel(&gz, 6)
	z.Write(data)
	z.Close()
	fmt.Printf("gowork: %d bytes, %d distinct words\n", len(data), len(list))
	fmt.Printf("top %s\n", top)
	fmt.Printf("sha256 %x\n", sha256.Sum256(data))
	fmt.Printf("gzip %d bytes, sha256 %x\n", gz.Len(), sha256.Sum256(gz.Bytes()))
}
