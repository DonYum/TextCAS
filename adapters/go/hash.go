package textcas

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"strings"
	"unicode/utf8"
)

// ValidateHash verifies that h is a lowercase 64-character hexadecimal SHA-256 digest.
func ValidateHash(h string) error {
	if len(h) != 64 {
		return fmt.Errorf("%w: %q (expected 64 lowercase hex chars)", ErrInvalidHash, h)
	}
	for i := 0; i < len(h); i++ {
		b := h[i]
		if !((b >= '0' && b <= '9') || (b >= 'a' && b <= 'f')) {
			return fmt.Errorf("%w: %q (expected 64 lowercase hex chars)", ErrInvalidHash, h)
		}
	}
	return nil
}

// HashBytes computes the lowercase hex cryptographic digest of raw bytes.
func HashBytes(alg HashAlg, data []byte) (string, error) {
	switch alg {
	case "", HashAlgSHA256:
		sum := sha256.Sum256(data)
		return hex.EncodeToString(sum[:]), nil
	default:
		return "", fmt.Errorf("%w: %q", ErrUnsupportedHashAlg, alg)
	}
}

// HashString computes the lowercase hex cryptographic digest of a UTF-8 string.
func HashString(alg HashAlg, text string) (string, error) {
	return HashBytes(alg, []byte(text))
}

// SHA256Hex returns the lowercase 64-hex SHA-256 digest of data.
func SHA256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

// ValidateIdentifier validates scope_id or doc_id per spec/README.md §1
// (1..=256 UTF-8 bytes, no NUL byte).
func ValidateIdentifier(kind, value string) error {
	if len(value) == 0 {
		return fmt.Errorf("%w: %s must not be empty", ErrInvalidIdentifier, kind)
	}
	if len(value) > 256 {
		return fmt.Errorf("%w: %s exceeds 256 UTF-8 bytes (got %d)", ErrInvalidIdentifier, kind, len(value))
	}
	if strings.IndexByte(value, 0) >= 0 {
		return fmt.Errorf("%w: %s must not contain NUL byte", ErrInvalidIdentifier, kind)
	}
	if !utf8.ValidString(value) {
		return fmt.Errorf("%w: %s must be valid UTF-8", ErrInvalidIdentifier, kind)
	}
	return nil
}

// ValidateRFC3339Timestamp validates an RFC 3339 date-time string matching textcas-core's rules.
func ValidateRFC3339Timestamp(value string) error {
	invalid := func() error {
		return fmt.Errorf("%w: %q", ErrInvalidTimestamp, value)
	}
	if len(value) < 20 {
		return invalid()
	}
	parseDigits := func(s string) (uint32, bool) {
		if len(s) == 0 {
			return 0, false
		}
		var acc uint32
		for i := 0; i < len(s); i++ {
			b := s[i]
			if b < '0' || b > '9' {
				return 0, false
			}
			acc = acc*10 + uint32(b-'0')
		}
		return acc, true
	}

	if value[4] != '-' || value[7] != '-' ||
		(value[10] != 'T' && value[10] != 't') ||
		value[13] != ':' || value[16] != ':' {
		return invalid()
	}

	year, ok := parseDigits(value[0:4])
	if !ok {
		return invalid()
	}
	month, ok := parseDigits(value[5:7])
	if !ok || month < 1 || month > 12 {
		return invalid()
	}
	day, ok := parseDigits(value[8:10])
	if !ok {
		return invalid()
	}
	hour, ok := parseDigits(value[11:13])
	if !ok {
		return invalid()
	}
	minute, ok := parseDigits(value[14:16])
	if !ok {
		return invalid()
	}
	second, ok := parseDigits(value[17:19])
	if !ok {
		return invalid()
	}

	isLeap := (year%4 == 0 && year%100 != 0) || (year%400 == 0)
	var maxDay uint32
	switch month {
	case 1, 3, 5, 7, 8, 10, 12:
		maxDay = 31
	case 4, 6, 9, 11:
		maxDay = 30
	case 2:
		if isLeap {
			maxDay = 29
		} else {
			maxDay = 28
		}
	default:
		return invalid()
	}
	if day < 1 || day > maxDay || hour > 23 || minute > 59 || second > 60 {
		return invalid()
	}

	idx := 19
	if idx < len(value) && value[idx] == '.' {
		idx++
		fracStart := idx
		for idx < len(value) && value[idx] >= '0' && value[idx] <= '9' {
			idx++
		}
		if idx == fracStart {
			return invalid()
		}
	}
	if idx >= len(value) {
		return invalid()
	}
	switch value[idx] {
	case 'Z', 'z':
		if idx+1 != len(value) {
			return invalid()
		}
	case '+', '-':
		if idx+6 != len(value) || value[idx+3] != ':' {
			return invalid()
		}
		offH, ok := parseDigits(value[idx+1 : idx+3])
		if !ok || offH > 23 {
			return invalid()
		}
		offM, ok := parseDigits(value[idx+4 : idx+6])
		if !ok || offM > 59 {
			return invalid()
		}
	default:
		return invalid()
	}
	return nil
}
