package pgstore

import (
	"errors"
	"fmt"
)

var (
	// ErrNoRows is normalized from sql.ErrNoRows and pgx.ErrNoRows by driver adapters.
	ErrNoRows = errors.New("pgstore: no rows in result set")
	// ErrVersionConflict indicates an optimistic concurrency expected_version mismatch.
	ErrVersionConflict = errors.New("version conflict")
	// ErrVersionNotFound indicates the requested document version does not exist.
	ErrVersionNotFound = errors.New("version not found")
	// ErrSchemaNotInstalled indicates spec/postgres.sql tables have not been applied.
	ErrSchemaNotInstalled = errors.New("missing PostgreSQL tables, apply spec/postgres.sql first")
	// ErrInvalidNullByte indicates a NUL byte (\x00) which PostgreSQL JSONB/text cannot store.
	ErrInvalidNullByte = errors.New("PostgreSQL text/JSONB cannot contain NUL byte")
)

// VersionConflictError carries structured conflict coordinates matching Rust StoreError::VersionConflict.
type VersionConflictError struct {
	ScopeID  string
	DocID    string
	Expected uint64
	Actual   uint64
}

func (e *VersionConflictError) Error() string {
	return fmt.Sprintf(
		"version conflict for %s/%s: expected version %d, actual latest version is %d",
		e.ScopeID, e.DocID, e.Expected, e.Actual,
	)
}

func (e *VersionConflictError) Unwrap() error {
	return ErrVersionConflict
}

// VersionNotFoundError carries structured not-found coordinates.
type VersionNotFoundError struct {
	ScopeID string
	DocID   string
	Version uint64
}

func (e *VersionNotFoundError) Error() string {
	return fmt.Sprintf("version %d not found for %s/%s", e.Version, e.ScopeID, e.DocID)
}

func (e *VersionNotFoundError) Unwrap() error {
	return ErrVersionNotFound
}
