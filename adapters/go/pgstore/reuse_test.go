package pgstore

import (
	"errors"
	"testing"

	textcas "github.com/DonYum/TextCAS/adapters/go"
)

func TestConflictingReadback(t *testing.T) {
	key := textcas.SHA256Hex([]byte("left"))
	incoming := []textcas.ChunkPayload{{Hash: key, Bytes: []byte("left")}}
	// Simulate an inconsistent row at the post-verification boundary.
	if err := compareReadback(incoming, map[string][]byte{key: []byte("east")}); !errors.Is(err, textcas.ErrHashMismatch) {
		t.Fatalf("accepted conflicting bytes: %v", err)
	}
}
