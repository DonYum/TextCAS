package textcas

import (
	"bytes"
	"fmt"
	"sort"
	"strings"
	"unicode/utf8"
)

// RequiredChunkHashes returns the deduplicated, lexicographically sorted list of chunk and
// tree node hashes directly referenced by m.
func RequiredChunkHashes(m *Manifest) ([]string, error) {
	if err := m.ValidateStructure(); err != nil {
		return nil, err
	}
	seen := make(map[string]struct{})
	for _, entry := range m.Entries {
		if entry.Type == EntryTypeChunk || entry.Type == EntryTypeTree {
			seen[entry.Hash] = struct{}{}
		}
	}
	hashes := make([]string, 0, len(seen))
	for h := range seen {
		hashes = append(hashes, h)
	}
	sort.Strings(hashes)
	return hashes, nil
}

// VerifyChunk validates a single chunk's byte size, cryptographic hash digest, and UTF-8 validity.
func VerifyChunk(alg HashAlg, expectedHash string, expectedSize uint64, data []byte) (string, error) {
	if err := ValidateHash(expectedHash); err != nil {
		return "", err
	}
	actualSize := uint64(len(data))
	if actualSize != expectedSize {
		return "", fmt.Errorf("%w: %s expected %d bytes, got %d bytes", ErrSizeMismatch, expectedHash, expectedSize, actualSize)
	}
	actualHash, err := HashBytes(alg, data)
	if err != nil {
		return "", err
	}
	if actualHash != expectedHash {
		return "", fmt.Errorf("%w: expected %s, got %s", ErrHashMismatch, expectedHash, actualHash)
	}
	if !utf8.Valid(data) {
		return "", fmt.Errorf("%w: %s", ErrInvalidUTF8, expectedHash)
	}
	return string(data), nil
}

// NormalizeChunksForWrite validates, deduplicates, and sorts chunks in strictly ascending ASCII
// hash order (deadlock prevention per spec/README.md §7.3).
func NormalizeChunksForWrite(alg HashAlg, chunks []ChunkPayload) ([]ChunkPayload, error) {
	if len(chunks) == 0 {
		return nil, nil
	}
	unique := make(map[string][]byte, len(chunks))
	for _, c := range chunks {
		if _, err := VerifyChunk(alg, c.Hash, uint64(len(c.Bytes)), c.Bytes); err != nil {
			return nil, err
		}
		if previous, exists := unique[c.Hash]; exists {
			if !bytes.Equal(previous, c.Bytes) {
				return nil, fmt.Errorf("%w: conflicting plaintext for %s", ErrHashMismatch, c.Hash)
			}
		} else {
			cp := make([]byte, len(c.Bytes))
			copy(cp, c.Bytes)
			unique[c.Hash] = cp
		}
	}
	hashes := make([]string, 0, len(unique))
	for h := range unique {
		hashes = append(hashes, h)
	}
	sort.Strings(hashes)
	out := make([]ChunkPayload, 0, len(hashes))
	for _, h := range hashes {
		out = append(out, ChunkPayload{Hash: h, Bytes: unique[h]})
	}
	return out, nil
}

type reconstructCounts struct {
	inline int
	leaves int
	unique map[string]struct{}
}

func appendEntries(
	alg HashAlg,
	entries []ManifestEntry,
	chunks map[string][]byte,
	b *strings.Builder,
	counts *reconstructCounts,
) error {
	for _, entry := range entries {
		switch entry.Type {
		case EntryTypeInline:
			counts.inline++
			b.WriteString(entry.Text)
		case EntryTypeChunk:
			raw, ok := chunks[entry.Hash]
			if !ok {
				return fmt.Errorf("%w: %s", ErrMissingChunk, entry.Hash)
			}
			counts.unique[entry.Hash] = struct{}{}
			counts.leaves++
			verified, err := VerifyChunk(alg, entry.Hash, entry.Size, raw)
			if err != nil {
				return err
			}
			b.WriteString(verified)
		case EntryTypeTree:
			raw, ok := chunks[entry.Hash]
			if !ok {
				return fmt.Errorf("%w: %s", ErrMissingChunk, entry.Hash)
			}
			counts.unique[entry.Hash] = struct{}{}
			children, err := TreeChildren(alg, entry, raw)
			if err != nil {
				return err
			}
			if err := appendEntries(alg, children, chunks, b, counts); err != nil {
				return err
			}
		default:
			return fmt.Errorf("%w: %q", ErrUnsupportedEntryType, entry.Type)
		}
	}
	return nil
}

func reconstructWithCounts(m *Manifest, chunks map[string][]byte) (string, reconstructCounts, error) {
	if err := m.ValidateStructure(); err != nil {
		return "", reconstructCounts{}, err
	}
	var b strings.Builder
	if m.TotalBytes <= 64*1024*1024 {
		b.Grow(int(m.TotalBytes))
	}
	counts := reconstructCounts{
		unique: make(map[string]struct{}),
	}
	if err := appendEntries(m.HashAlg, m.Entries, chunks, &b, &counts); err != nil {
		return "", reconstructCounts{}, err
	}

	text := b.String()
	if uint64(len(text)) != m.TotalBytes {
		return "", reconstructCounts{}, fmt.Errorf("%w: expected %d, got %d", ErrTotalBytesMismatch, m.TotalBytes, len(text))
	}
	actualContentHash, err := HashBytes(m.HashAlg, []byte(text))
	if err != nil {
		return "", reconstructCounts{}, err
	}
	if actualContentHash != m.ContentHash {
		return "", reconstructCounts{}, fmt.Errorf("%w: expected %s, got %s", ErrContentHashMismatch, m.ContentHash, actualContentHash)
	}
	return text, counts, nil
}

// ReconstructText reconstructs the complete UTF-8 text from m and its resolved chunks/tree nodes,
// verifying every chunk and tree node hash, byte length, UTF-8 validity, total_bytes, and content_hash.
func ReconstructText(m *Manifest, chunks map[string][]byte) (string, error) {
	text, _, err := reconstructWithCounts(m, chunks)
	return text, err
}

// VerifyManifestIntegrity verifies structural and cryptographic integrity of m and all its chunks
// and recursive tree nodes.
func VerifyManifestIntegrity(m *Manifest, chunks map[string][]byte) (*VerifyReport, error) {
	_, counts, err := reconstructWithCounts(m, chunks)
	if err != nil {
		return nil, err
	}
	return &VerifyReport{
		ScopeID:              m.ScopeID,
		DocID:                m.DocID,
		Version:              m.Version,
		TotalBytes:           m.TotalBytes,
		ContentHash:          m.ContentHash,
		InlineEntries:        counts.inline,
		ChunkEntries:         counts.leaves,
		UniqueChunksVerified: len(counts.unique),
	}, nil
}
