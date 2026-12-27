package logicalid

import (
	"os"
	"strconv"
	"strings"
	"testing"
)

// Rust / C# と共通のテストベクタ。
func TestFromNameMatchesSharedVectors(t *testing.T) {
	data, err := os.ReadFile("../../../testdata/logical_id_vectors.tsv")
	if err != nil {
		t.Fatal(err)
	}
	n := 0
	for _, line := range strings.Split(strings.TrimSuffix(string(data), "\n"), "\n") {
		if strings.HasPrefix(line, "#") {
			continue
		}
		hex, name, ok := strings.Cut(strings.TrimSuffix(line, "\r"), "\t")
		if !ok {
			t.Fatalf("bad line %q", line)
		}
		want, err := strconv.ParseUint(hex, 16, 32)
		if err != nil {
			t.Fatal(err)
		}
		if got := FromName(name); got != uint32(want) {
			t.Errorf("FromName(%q) = %08x, want %08x", name, got, want)
		}
		n++
	}
	if n < 10 {
		t.Fatalf("only %d vectors", n)
	}
}
