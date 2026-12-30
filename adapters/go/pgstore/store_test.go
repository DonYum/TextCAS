package pgstore

import (
	"errors"
	"testing"

	textcas "github.com/DonYum/TextCAS/adapters/go"
)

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
