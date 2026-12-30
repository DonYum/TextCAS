package textcas

import (
	"bytes"
	"sort"
	"strings"
)

// ChunkStrategy selects the write-side text segmentation policy.
type ChunkStrategy string

const (
	// StrategyMarkdown splits along top-level Markdown block boundaries.
	StrategyMarkdown ChunkStrategy = "markdown"
	// StrategyParagraph splits on blank-line paragraph boundaries (\n\n or \r\n\r\n).
	StrategyParagraph ChunkStrategy = "paragraph"
)

// ChunkConfig configures ChunkText.
type ChunkConfig struct {
	// InlineThreshold specifies the byte length strictly below which segments are stored inline.
	// Use DefaultChunkConfig() to obtain the default threshold of 256 bytes; a value of 0 stores
	// every non-empty segment as a content-addressed chunk.
	InlineThreshold int
	Strategy        ChunkStrategy
	HashAlg         HashAlg
}

// DefaultChunkConfig returns the TextCAS v0.1 default write-side chunking configuration.
func DefaultChunkConfig() ChunkConfig {
	return ChunkConfig{
		InlineThreshold: DefaultInlineThreshold,
		Strategy:        StrategyMarkdown,
		HashAlg:         HashAlgSHA256,
	}
}

// ChunkPayload represents an immutable content-addressed leaf chunk emitted by ChunkText.
type ChunkPayload struct {
	Hash  string
	Bytes []byte
}

// ChunkedDocument is the pure-compute output of ChunkText.
type ChunkedDocument struct {
	Entries     []ManifestEntry
	Chunks      []ChunkPayload
	TotalBytes  uint64
	ContentHash string
}

// ChunkText splits text losslessly into inline entries and deduplicated, hash-sorted chunks.
// Concatenating all entries in order reproduces text byte-for-byte.
func ChunkText(text string, cfg ChunkConfig) ChunkedDocument {
	alg := cfg.HashAlg
	if alg == "" {
		alg = HashAlgSHA256
	}
	strategy := cfg.Strategy
	if strategy == "" {
		strategy = StrategyMarkdown
	}
	threshold := cfg.InlineThreshold
	if threshold < 0 {
		threshold = 0
	}

	contentHash := SHA256Hex([]byte(text))
	totalBytes := uint64(len(text))

	if len(text) == 0 {
		return ChunkedDocument{
			Entries:     []ManifestEntry{},
			Chunks:      []ChunkPayload{},
			TotalBytes:  0,
			ContentHash: contentHash,
		}
	}

	var cuts []int
	switch strategy {
	case StrategyParagraph:
		cuts = blankLineBoundaries(text)
	default:
		cuts = markdownBlockBoundaries(text)
	}

	entries := make([]ManifestEntry, 0, len(cuts)+1)
	unique := make(map[string][]byte)

	emit := func(segment string) {
		if len(segment) < threshold {
			entries = append(entries, ManifestEntry{
				Type: EntryTypeInline,
				Text: segment,
			})
			return
		}
		raw := []byte(segment)
		h := SHA256Hex(raw)
		if previous, exists := unique[h]; exists {
			if !bytes.Equal(previous, raw) {
				// Preserve the text without publishing an ambiguous reference.
				entries = append(entries, ManifestEntry{Type: EntryTypeInline, Text: segment})
				return
			}
		} else {
			unique[h] = raw
		}
		entries = append(entries, ManifestEntry{
			Type: EntryTypeChunk,
			Hash: h,
			Size: uint64(len(raw)),
		})
	}

	start := 0
	for _, end := range cuts {
		if end <= start || end > len(text) {
			continue
		}
		emit(text[start:end])
		start = end
	}
	if start < len(text) {
		emit(text[start:])
	}

	hashes := make([]string, 0, len(unique))
	for h := range unique {
		hashes = append(hashes, h)
	}
	sort.Strings(hashes)

	chunks := make([]ChunkPayload, 0, len(hashes))
	for _, h := range hashes {
		chunks = append(chunks, ChunkPayload{
			Hash:  h,
			Bytes: unique[h],
		})
	}

	return ChunkedDocument{
		Entries:     entries,
		Chunks:      chunks,
		TotalBytes:  totalBytes,
		ContentHash: contentHash,
	}
}

// blankLineBoundaries mirrors textcas-core's blank_line_boundaries byte-for-byte.
func blankLineBoundaries(text string) []int {
	var boundaries []int
	n := len(text)
	i := 0
	lastCut := 0

	for i < n {
		if text[i] == '\n' {
			next := i + 1
			if next < n && text[next] == '\n' {
				end := next + 1
				for end < n && text[end] == '\n' {
					end++
				}
				if end < n && end > lastCut {
					boundaries = append(boundaries, end)
					lastCut = end
				}
				i = end
				continue
			} else if next+1 < n && text[next] == '\r' && text[next+1] == '\n' {
				end := next + 2
				for end+1 < n && text[end] == '\r' && text[end+1] == '\n' {
					end += 2
				}
				if end < n && end > lastCut {
					boundaries = append(boundaries, end)
					lastCut = end
				}
				i = end
				continue
			}
		}
		i++
	}
	return boundaries
}

type mdBlockKind int

const (
	mdNone mdBlockKind = iota
	mdHeading
	mdFence
	mdList
	mdQuote
	mdParagraph
)

// markdownBlockBoundaries splits along top-level CommonMark/GFM block start offsets
// using pure Go stdlib, preserving all bytes (including CRLF/CR/trailing whitespace).
func markdownBlockBoundaries(text string) []int {
	var boundaries []int
	lastCut := 0
	addCut := func(pos int) {
		if pos > lastCut && pos < len(text) {
			boundaries = append(boundaries, pos)
			lastCut = pos
		}
	}

	n := len(text)
	pos := 0
	state := mdNone
	fenceChar := byte(0)
	fenceLen := 0
	sawBlank := false

	for pos < n {
		lineStart := pos
		lineEnd := pos
		for lineEnd < n && text[lineEnd] != '\n' {
			lineEnd++
		}
		nextPos := lineEnd
		if nextPos < n && text[nextPos] == '\n' {
			nextPos++
		}
		line := text[lineStart:lineEnd]
		trimmedCR := strings.TrimSuffix(line, "\r")

		if state == mdFence {
			if isClosingFence(trimmedCR, fenceChar, fenceLen) {
				state = mdNone
				sawBlank = true
			}
			pos = nextPos
			continue
		}

		if isBlankLine(trimmedCR) {
			sawBlank = true
			if state != mdList {
				state = mdNone
			}
			pos = nextPos
			continue
		}

		// Non-blank line outside a fenced code block.
		if ch, flen, ok := parseOpeningFence(trimmedCR); ok {
			addCut(lineStart)
			state = mdFence
			fenceChar = ch
			fenceLen = flen
			sawBlank = false
			pos = nextPos
			continue
		}

		if isATXHeading(trimmedCR) {
			addCut(lineStart)
			state = mdHeading
			sawBlank = false
			pos = nextPos
			continue
		}

		if isThematicBreak(trimmedCR) {
			addCut(lineStart)
			state = mdNone
			sawBlank = true
			pos = nextPos
			continue
		}

		if isBlockQuote(trimmedCR) {
			if state != mdQuote || sawBlank {
				addCut(lineStart)
			}
			state = mdQuote
			sawBlank = false
			pos = nextPos
			continue
		}

		if isListItem(trimmedCR) {
			if state != mdList {
				addCut(lineStart)
			}
			state = mdList
			sawBlank = false
			pos = nextPos
			continue
		}

		// Ordinary text line (paragraph or continuation).
		if state == mdNone || state == mdHeading || (sawBlank && !(state == mdList && isIndented(trimmedCR))) {
			addCut(lineStart)
			state = mdParagraph
		}
		sawBlank = false
		pos = nextPos
	}

	return boundaries
}

func isBlankLine(s string) bool {
	for i := 0; i < len(s); i++ {
		if s[i] != ' ' && s[i] != '\t' {
			return false
		}
	}
	return true
}

func countLeadingSpaces(s string) int {
	i := 0
	for i < len(s) && s[i] == ' ' {
		i++
	}
	return i
}

func isIndented(s string) bool {
	return strings.HasPrefix(s, "  ") || strings.HasPrefix(s, "\t")
}

func parseOpeningFence(s string) (byte, int, bool) {
	spaces := countLeadingSpaces(s)
	if spaces > 3 || spaces >= len(s) {
		return 0, 0, false
	}
	ch := s[spaces]
	if ch != '`' && ch != '~' {
		return 0, 0, false
	}
	i := spaces
	for i < len(s) && s[i] == ch {
		i++
	}
	flen := i - spaces
	if flen < 3 {
		return 0, 0, false
	}
	// Backtick info strings cannot contain backticks in CommonMark.
	if ch == '`' && strings.IndexByte(s[i:], '`') >= 0 {
		return 0, 0, false
	}
	return ch, flen, true
}

func isClosingFence(s string, fenceChar byte, fenceLen int) bool {
	spaces := countLeadingSpaces(s)
	if spaces > 3 || spaces >= len(s) {
		return false
	}
	i := spaces
	for i < len(s) && s[i] == fenceChar {
		i++
	}
	if i-spaces < fenceLen {
		return false
	}
	return isBlankLine(s[i:])
}

func isATXHeading(s string) bool {
	spaces := countLeadingSpaces(s)
	if spaces > 3 || spaces >= len(s) || s[spaces] != '#' {
		return false
	}
	i := spaces
	for i < len(s) && s[i] == '#' {
		i++
	}
	level := i - spaces
	if level < 1 || level > 6 {
		return false
	}
	return i == len(s) || s[i] == ' ' || s[i] == '\t'
}

func isThematicBreak(s string) bool {
	spaces := countLeadingSpaces(s)
	if spaces > 3 || spaces >= len(s) {
		return false
	}
	marker := s[spaces]
	if marker != '-' && marker != '*' && marker != '_' {
		return false
	}
	count := 0
	for i := spaces; i < len(s); i++ {
		if s[i] == marker {
			count++
		} else if s[i] != ' ' && s[i] != '\t' {
			return false
		}
	}
	return count >= 3
}

func isBlockQuote(s string) bool {
	spaces := countLeadingSpaces(s)
	return spaces <= 3 && spaces < len(s) && s[spaces] == '>'
}

func isListItem(s string) bool {
	spaces := countLeadingSpaces(s)
	if spaces > 3 || spaces >= len(s) {
		return false
	}
	rest := s[spaces:]
	if len(rest) >= 2 && (rest[0] == '-' || rest[0] == '*' || rest[0] == '+') && (rest[1] == ' ' || rest[1] == '\t') {
		return true
	}
	i := 0
	for i < len(rest) && i < 9 && rest[i] >= '0' && rest[i] <= '9' {
		i++
	}
	if i > 0 && i+1 < len(rest) && (rest[i] == '.' || rest[i] == ')') && (rest[i+1] == ' ' || rest[i+1] == '\t') {
		return true
	}
	return false
}
