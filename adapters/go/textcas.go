// Package textcas provides a pure-Go, zero-CGO, zero-dependency implementation of the
// TextCAS v0.1 (Schema 1) Sans-I/O core specification: chunking, integrity verification,
// lossless text reconstruction, and two-stage / draft diffing.
package textcas

import (
	"encoding/json"
	"errors"
	"fmt"
	"unicode/utf8"
)

// SchemaVersion is the current TextCAS manifest schema version (v0.1 / Schema 1).
const SchemaVersion uint32 = 1

// DefaultInlineThreshold is the default short-segment inline threshold in UTF-8 bytes.
const DefaultInlineThreshold = 256

// HashAlg identifies the cryptographic hash algorithm used by a manifest.
type HashAlg string

const (
	HashAlgSHA256 HashAlg = "sha256"
)

// EntryType identifies a ManifestEntry variant.
type EntryType string

const (
	EntryTypeInline EntryType = "inline"
	EntryTypeChunk  EntryType = "chunk"
	EntryTypeTree   EntryType = "tree"
)

// Sentinel error categories matching textcas-core's CoreError variants.
var (
	ErrInvalidIdentifier        = errors.New("invalid identifier")
	ErrInvalidHash              = errors.New("invalid hash")
	ErrUnsupportedSchema        = errors.New("unsupported manifest schema")
	ErrUnsupportedHashAlg       = errors.New("unsupported hash algorithm")
	ErrUnsupportedEntryType     = errors.New("unsupported manifest entry type")
	ErrInvalidTree              = errors.New("invalid tree")
	ErrInvalidVersion           = errors.New("invalid version number")
	ErrInvalidParentVersion     = errors.New("invalid parent_version")
	ErrInvalidRestoredFrom      = errors.New("invalid restored_from")
	ErrInvalidTimestamp         = errors.New("invalid RFC 3339 timestamp")
	ErrManifestIdentityMismatch = errors.New("manifest identity mismatch")
	ErrMissingChunk             = errors.New("missing required chunk")
	ErrHashMismatch             = errors.New("chunk hash mismatch")
	ErrSizeMismatch             = errors.New("chunk size mismatch")
	ErrInvalidUTF8              = errors.New("chunk payload is not valid UTF-8")
	ErrTotalBytesMismatch       = errors.New("manifest total_bytes mismatch")
	ErrContentHashMismatch      = errors.New("manifest content_hash mismatch")
	ErrHashAlgorithmMismatch    = errors.New("hash algorithm mismatch")
	ErrInvalidDiffPlan          = errors.New("invalid diff plan")
)

// ManifestEntry is an ordered segment inside a Manifest (inline, chunk, or reserved tree).
type ManifestEntry struct {
	Type  EntryType `json:"type"`
	Text  string    `json:"text,omitempty"`
	Hash  string    `json:"hash,omitempty"`
	Size  uint64    `json:"size,omitempty"`
	Depth *uint32   `json:"depth,omitempty"`
}

// ByteLen returns the exact UTF-8 byte length contributed by this entry.
func (e ManifestEntry) ByteLen() uint64 {
	switch e.Type {
	case EntryTypeInline:
		return uint64(len(e.Text))
	case EntryTypeChunk, EntryTypeTree:
		return e.Size
	default:
		return 0
	}
}

// IsTree reports whether this entry is a reserved Schema 1 tree entry.
func (e ManifestEntry) IsTree() bool {
	return e.Type == EntryTypeTree
}

// MarshalJSON ensures exact Schema 1 JSON encoding for every variant (including empty inline text).
func (e ManifestEntry) MarshalJSON() ([]byte, error) {
	switch e.Type {
	case EntryTypeInline:
		return json.Marshal(struct {
			Type EntryType `json:"type"`
			Text string    `json:"text"`
		}{
			Type: EntryTypeInline,
			Text: e.Text,
		})
	case EntryTypeChunk:
		return json.Marshal(struct {
			Type EntryType `json:"type"`
			Hash string    `json:"hash"`
			Size uint64    `json:"size"`
		}{
			Type: EntryTypeChunk,
			Hash: e.Hash,
			Size: e.Size,
		})
	case EntryTypeTree:
		return json.Marshal(struct {
			Type  EntryType `json:"type"`
			Hash  string    `json:"hash"`
			Size  uint64    `json:"size"`
			Depth *uint32   `json:"depth,omitempty"`
		}{
			Type:  EntryTypeTree,
			Hash:  e.Hash,
			Size:  e.Size,
			Depth: e.Depth,
		})
	default:
		return nil, fmt.Errorf("%w: %q", ErrUnsupportedEntryType, e.Type)
	}
}

// UnmarshalJSON parses and validates the entry tag and hash syntax.
func (e *ManifestEntry) UnmarshalJSON(data []byte) error {
	var raw struct {
		Type  EntryType `json:"type"`
		Text  *string   `json:"text"`
		Hash  *string   `json:"hash"`
		Size  *uint64   `json:"size"`
		Depth *uint32   `json:"depth"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	switch raw.Type {
	case EntryTypeInline:
		if raw.Text == nil {
			return fmt.Errorf("%w: inline entry missing text", ErrUnsupportedEntryType)
		}
		*e = ManifestEntry{Type: EntryTypeInline, Text: *raw.Text}
		return nil
	case EntryTypeChunk:
		if raw.Hash == nil || raw.Size == nil {
			return fmt.Errorf("%w: chunk entry missing hash or size", ErrInvalidHash)
		}
		if err := ValidateHash(*raw.Hash); err != nil {
			return err
		}
		*e = ManifestEntry{Type: EntryTypeChunk, Hash: *raw.Hash, Size: *raw.Size}
		return nil
	case EntryTypeTree:
		if raw.Hash == nil || raw.Size == nil {
			return fmt.Errorf("%w: tree entry missing hash or size", ErrInvalidHash)
		}
		if err := ValidateHash(*raw.Hash); err != nil {
			return err
		}
		*e = ManifestEntry{Type: EntryTypeTree, Hash: *raw.Hash, Size: *raw.Size, Depth: raw.Depth}
		return nil
	default:
		return fmt.Errorf("%w: %q", ErrUnsupportedEntryType, raw.Type)
	}
}

// Manifest is a structured version manifest (Schema 1) conforming to spec/manifest.schema.json.
type Manifest struct {
	Schema        uint32          `json:"schema"`
	HashAlg       HashAlg         `json:"hash_alg"`
	ScopeID       string          `json:"scope_id"`
	DocID         string          `json:"doc_id"`
	Version       uint64          `json:"version"`
	ParentVersion *uint64         `json:"parent_version"`
	RestoredFrom  *uint64         `json:"restored_from"`
	CreatedAt     string          `json:"created_at"`
	Author        *string         `json:"author"`
	Message       *string         `json:"message"`
	TotalBytes    uint64          `json:"total_bytes"`
	ContentHash   string          `json:"content_hash"`
	Entries       []ManifestEntry `json:"entries"`
}

// VersionSummary is lightweight version metadata returned by ListVersions.
type VersionSummary struct {
	ScopeID       string  `json:"scope_id"`
	DocID         string  `json:"doc_id"`
	Version       uint64  `json:"version"`
	ParentVersion *uint64 `json:"parent_version"`
	RestoredFrom  *uint64 `json:"restored_from"`
	CreatedAt     string  `json:"created_at"`
	Author        *string `json:"author"`
	Message       *string `json:"message"`
	TotalBytes    uint64  `json:"total_bytes"`
	ContentHash   string  `json:"content_hash"`
	EntryCount    int     `json:"entry_count"`
	ChunkCount    int     `json:"chunk_count"`
}

// VerifyReport is produced by VerifyManifestIntegrity.
type VerifyReport struct {
	ScopeID              string `json:"scope_id"`
	DocID                string `json:"doc_id"`
	Version              uint64 `json:"version"`
	TotalBytes           uint64 `json:"total_bytes"`
	ContentHash          string `json:"content_hash"`
	InlineEntries        int    `json:"inline_entries"`
	ChunkEntries         int    `json:"chunk_entries"`
	UniqueChunksVerified int    `json:"unique_chunks_verified"`
}

// ValidateStructure verifies manifest structural invariants without loading chunk bodies.
func (m *Manifest) ValidateStructure() error {
	if m == nil {
		return fmt.Errorf("%w: manifest is nil", ErrUnsupportedSchema)
	}
	if m.Schema != SchemaVersion {
		return fmt.Errorf("%w: got %d (expected %d)", ErrUnsupportedSchema, m.Schema, SchemaVersion)
	}
	if m.HashAlg != HashAlgSHA256 {
		return fmt.Errorf("%w: %q", ErrUnsupportedHashAlg, m.HashAlg)
	}
	if err := ValidateIdentifier("scope_id", m.ScopeID); err != nil {
		return err
	}
	if err := ValidateIdentifier("doc_id", m.DocID); err != nil {
		return err
	}
	if m.Version == 0 {
		return fmt.Errorf("%w: 0 (must be >= 1)", ErrInvalidVersion)
	}
	if m.ParentVersion != nil {
		pv := *m.ParentVersion
		if m.Version == 1 || pv != m.Version-1 {
			return fmt.Errorf("%w: parent_version %d for version %d", ErrInvalidParentVersion, pv, m.Version)
		}
	}
	if m.RestoredFrom != nil {
		rf := *m.RestoredFrom
		if rf == 0 || rf >= m.Version {
			return fmt.Errorf("%w: restored_from %d for version %d", ErrInvalidRestoredFrom, rf, m.Version)
		}
	}
	if err := ValidateRFC3339Timestamp(m.CreatedAt); err != nil {
		return err
	}
	if err := ValidateHash(m.ContentHash); err != nil {
		return err
	}
	var computed uint64
	for _, entry := range m.Entries {
		switch entry.Type {
		case EntryTypeInline:
			if !utf8.ValidString(entry.Text) {
				return fmt.Errorf("%w: inline entry text is not valid UTF-8", ErrInvalidUTF8)
			}
			l := uint64(len(entry.Text))
			if computed > ^uint64(0)-l {
				return fmt.Errorf("%w: size overflow", ErrInvalidTree)
			}
			computed += l
		case EntryTypeChunk:
			if err := ValidateHash(entry.Hash); err != nil {
				return err
			}
			if computed > ^uint64(0)-entry.Size {
				return fmt.Errorf("%w: size overflow", ErrInvalidTree)
			}
			computed += entry.Size
		case EntryTypeTree:
			if err := ValidateHash(entry.Hash); err != nil {
				return err
			}
			if entry.Size == 0 || entry.Depth == nil || *entry.Depth < 1 || *entry.Depth > MaxTreeDepth {
				return fmt.Errorf("%w: invalid depth or empty subtree", ErrInvalidTree)
			}
			if computed > ^uint64(0)-entry.Size {
				return fmt.Errorf("%w: size overflow", ErrInvalidTree)
			}
			computed += entry.Size
		default:
			return fmt.Errorf("%w: %q", ErrUnsupportedEntryType, entry.Type)
		}
	}
	if computed != m.TotalBytes {
		return fmt.Errorf("%w: header claims %d, entries sum to %d", ErrTotalBytesMismatch, m.TotalBytes, computed)
	}
	return nil
}

// ValidateIdentity verifies that the manifest's scope_id, doc_id, and optional version match.
func (m *Manifest) ValidateIdentity(expectedScopeID, expectedDocID string, expectedVersion *uint64) error {
	if m.ScopeID != expectedScopeID {
		return fmt.Errorf("%w: scope_id expected %q, got %q", ErrManifestIdentityMismatch, expectedScopeID, m.ScopeID)
	}
	if m.DocID != expectedDocID {
		return fmt.Errorf("%w: doc_id expected %q, got %q", ErrManifestIdentityMismatch, expectedDocID, m.DocID)
	}
	if expectedVersion != nil && m.Version != *expectedVersion {
		return fmt.Errorf("%w: version expected %d, got %d", ErrManifestIdentityMismatch, *expectedVersion, m.Version)
	}
	return nil
}

// EnsureV01EntriesSupported rejects reserved tree entries in v0.1 single-layer processing.
func (m *Manifest) EnsureV01EntriesSupported() error {
	for _, entry := range m.Entries {
		if entry.IsTree() {
			return fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		}
	}
	return nil
}

// Summary projects this manifest into a lightweight VersionSummary.
func (m *Manifest) Summary() VersionSummary {
	chunkCount := 0
	for _, entry := range m.Entries {
		if entry.Type == EntryTypeChunk {
			chunkCount++
		}
	}
	return VersionSummary{
		ScopeID:       m.ScopeID,
		DocID:         m.DocID,
		Version:       m.Version,
		ParentVersion: m.ParentVersion,
		RestoredFrom:  m.RestoredFrom,
		CreatedAt:     m.CreatedAt,
		Author:        m.Author,
		Message:       m.Message,
		TotalBytes:    m.TotalBytes,
		ContentHash:   m.ContentHash,
		EntryCount:    len(m.Entries),
		ChunkCount:    chunkCount,
	}
}
