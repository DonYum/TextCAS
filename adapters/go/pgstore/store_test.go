package pgstore

import (
	"context"
	"errors"
	"strings"
	"testing"

	textcas "github.com/DonYum/TextCAS/adapters/go"
)

type panicDBTX struct {
	calls int
}

func (p *panicDBTX) Exec(context.Context, string, ...any) (int64, error) {
	p.calls++
	return 0, errors.New("unexpected DB Exec call")
}

func (p *panicDBTX) Query(context.Context, string, ...any) (Rows, error) {
	p.calls++
	return nil, errors.New("unexpected DB Query call")
}

func (p *panicDBTX) QueryRow(context.Context, string, ...any) Row {
	p.calls++
	return panicRow{}
}

type panicRow struct{}

func (panicRow) Scan(...any) error {
	return errors.New("unexpected DB QueryRow call")
}

func TestErrorUnwrappingAndValidationHelpers(t *testing.T) {
	conflict := &VersionConflictError{
		ScopeID:  "tenant-a",
		DocID:    "doc-1",
		Expected: 2,
		Actual:   3,
	}
	if !errors.Is(conflict, ErrVersionConflict) {
		t.Fatalf("VersionConflictError should unwrap to ErrVersionConflict")
	}

	notFound := &VersionNotFoundError{
		ScopeID: "tenant-a",
		DocID:   "doc-1",
		Version: 99,
	}
	if !errors.Is(notFound, ErrVersionNotFound) {
		t.Fatalf("VersionNotFoundError should unwrap to ErrVersionNotFound")
	}

	badAuthor := "alice\x00bob"
	m := &textcas.Manifest{
		Author: &badAuthor,
	}
	if err := validateNoJSONBNUL(m); !errors.Is(err, ErrInvalidNullByte) {
		t.Fatalf("expected ErrInvalidNullByte for NUL in author, got %v", err)
	}
}

func TestSaveVersionRejectsInvalidUTF8BeforeAnyDBCall(t *testing.T) {
	ctx := context.Background()
	cases := []struct {
		name string
		text string
		cfg  *textcas.ChunkConfig
	}{
		{
			name: "inline_invalid_utf8",
			text: string([]byte{0xff}),
			cfg:  nil, // default threshold 256 -> would be inline
		},
		{
			name: "external_chunk_threshold_zero",
			text: string([]byte{0xff}),
			cfg:  &textcas.ChunkConfig{InlineThreshold: 0},
		},
		{
			name: "external_chunk_over_256_bytes",
			text: strings.Repeat("a", 300) + string([]byte{0xff}),
			cfg:  nil,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			db := &panicDBTX{}
			txStore := NewTxStore(db)
			_, err := txStore.SaveVersion(ctx, "scope-a", "doc-a", tc.text, SaveOptions{
				ChunkConfig: tc.cfg,
			})
			if !errors.Is(err, textcas.ErrInvalidUTF8) {
				t.Fatalf("expected ErrInvalidUTF8, got %v", err)
			}
			if db.calls != 0 {
				t.Fatalf("expected 0 DB calls on invalid UTF-8 rejection, got %d", db.calls)
			}
		})
	}
}
