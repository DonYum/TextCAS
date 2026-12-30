package textcas

import (
	"fmt"
	"sort"
	"strings"
	"unicode/utf8"
)

// RequiredChunkHashes returns the deduplicated, lexicographically sorted list of chunk hashes
// required to reconstruct m.
func RequiredChunkHashes(m *Manifest) ([]string, error) {
	if err := m.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := m.EnsureV01EntriesSupported(); err != nil {
		return nil, err
	}
	seen := make(map[string]struct{})
	for _, entry := range m.Entries {
		if entry.Type == EntryTypeChunk {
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
		if _, exists := unique[c.Hash]; !exists {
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

// ReconstructText reconstructs the complete UTF-8 text from m and its resolved chunks, verifying
// every chunk size, hash, UTF-8 validity, total_bytes, and overall content_hash.
func ReconstructText(m *Manifest, chunks map[string][]byte) (string, error) {
	if err := m.ValidateStructure(); err != nil {
		return "", err
	}
	if err := m.EnsureV01EntriesSupported(); err != nil {
		return "", err
	}

	var b strings.Builder
	b.Grow(int(m.TotalBytes))
	for _, entry := range m.Entries {
		switch entry.Type {
		case EntryTypeInline:
			b.WriteString(entry.Text)
		case EntryTypeChunk:
			raw, ok := chunks[entry.Hash]
			if !ok {
				return "", fmt.Errorf("%w: %s", ErrMissingChunk, entry.Hash)
			}
			verified, err := VerifyChunk(m.HashAlg, entry.Hash, entry.Size, raw)
			if err != nil {
				return "", err
			}
			b.WriteString(verified)
		case EntryTypeTree:
			return "", fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		default:
			return "", fmt.Errorf("%w: %q", ErrUnsupportedEntryType, entry.Type)
		}
	}

	text := b.String()
	if uint64(len(text)) != m.TotalBytes {
		return "", fmt.Errorf("%w: expected %d, got %d", ErrTotalBytesMismatch, m.TotalBytes, len(text))
	}
	actualContentHash, err := HashBytes(m.HashAlg, []byte(text))
	if err != nil {
		return "", err
	}
	if actualContentHash != m.ContentHash {
		return "", fmt.Errorf("%w: expected %s, got %s", ErrContentHashMismatch, m.ContentHash, actualContentHash)
	}
	return text, nil
}

// VerifyManifestIntegrity verifies structural and cryptographic integrity of m and all its chunks.
func VerifyManifestIntegrity(m *Manifest, chunks map[string][]byte) (*VerifyReport, error) {
	if _, err := ReconstructText(m, chunks); err != nil {
		return nil, err
	}
	inlineEntries := 0
	chunkEntries := 0
	unique := make(map[string]struct{})
	for _, entry := range m.Entries {
		switch entry.Type {
		case EntryTypeInline:
			inlineEntries++
		case EntryTypeChunk:
			chunkEntries++
			unique[entry.Hash] = struct{}{}
		case EntryTypeTree:
			return nil, fmt.Errorf("%w: 'tree'", ErrUnsupportedEntryType)
		}
	}
	return &VerifyReport{
		ScopeID:              m.ScopeID,
		DocID:                m.DocID,
		Version:              m.Version,
		TotalBytes:           m.TotalBytes,
		ContentHash:          m.ContentHash,
		InlineEntries:        inlineEntries,
		ChunkEntries:         chunkEntries,
		UniqueChunksVerified: len(unique),
	}, nil
}
