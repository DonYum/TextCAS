// Package pgstore implements the TextCAS v0.1 PostgreSQL protocol (spec/postgres.sql &
// spec/README.md §8) over a minimal driver-agnostic DBTX interface with zero third-party
// dependencies. Use sqlstore (for *sql.DB / *sql.Tx) or pgxstore (for pgx.Tx / *pgxpool.Pool)
// to bind it to your database driver and reuse caller-owned transactions.
package pgstore

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"strings"
	"time"
	"unicode/utf8"

	textcas "github.com/DonYum/TextCAS/adapters/go"
)

// Row is a minimal single-row scanner normalized so missing rows return ErrNoRows.
type Row interface {
	Scan(dest ...any) error
}

// Rows is a minimal multi-row cursor.
type Rows interface {
	Next() bool
	Scan(dest ...any) error
	Err() error
	Close()
}

// DBTX is the minimal query interface satisfied by wrapped *sql.Tx, *sql.DB, pgx.Tx,
// *pgx.Conn, and *pgxpool.Pool.
type DBTX interface {
	Exec(ctx context.Context, query string, args ...any) (int64, error)
	Query(ctx context.Context, query string, args ...any) (Rows, error)
	QueryRow(ctx context.Context, query string, args ...any) Row
}

// TxRunner runs a callback inside a PostgreSQL READ COMMITTED transaction.
type TxRunner interface {
	RunInReadCommittedTx(ctx context.Context, fn func(tx DBTX) error) error
}

// SaveOptions controls SaveVersion and Restore behavior.
type SaveOptions struct {
	ExpectedVersion *uint64
	SkipIfUnchanged bool
	CreatedAt       string
	Author          *string
	Message         *string
	ChunkConfig     *textcas.ChunkConfig
}

// SaveResult describes the outcome of SaveVersion.
type SaveResult struct {
	Manifest      *textcas.Manifest
	ChunksWritten int
	ChunksReused  int
	Unchanged     bool
}

// ChunkStoreStats summarizes chunks stored for a scope.
type ChunkStoreStats struct {
	UniqueChunks uint64
	StoredBytes  uint64
}

// DocumentSummary summarizes a document's latest version within a scope.
type DocumentSummary struct {
	ScopeID       string  `json:"scope_id"`
	DocID         string  `json:"doc_id"`
	LatestVersion uint64  `json:"latest_version"`
	VersionCount  uint64  `json:"version_count"`
	TotalBytes    uint64  `json:"total_bytes"`
	ContentHash   string  `json:"content_hash"`
	UpdatedAt     string  `json:"updated_at"`
	Author        *string `json:"author"`
	Message       *string `json:"message"`
}

// TxStore executes TextCAS operations directly on a caller-owned transaction (pgx.Tx / *sql.Tx).
// It never calls Begin, Commit, or Rollback.
type TxStore struct {
	tx DBTX
}

// NewTxStore binds TextCAS operations to an existing caller-owned transaction.
func NewTxStore(tx DBTX) *TxStore {
	return &TxStore{tx: tx}
}

// Store executes reads on a pool/DB and wraps writes in READ COMMITTED transactions via runner.
type Store struct {
	db     DBTX
	runner TxRunner
}

// NewStore creates a pool/DB-backed TextCAS PostgreSQL store.
func NewStore(db DBTX, runner TxRunner) *Store {
	return &Store{db: db, runner: runner}
}

// WithTx returns a TxStore bound to a caller-managed transaction.
func (s *Store) WithTx(tx DBTX) *TxStore {
	return NewTxStore(tx)
}

// CheckSchema verifies that textcas_chunks and textcas_manifests exist in the current search_path.
func (t *TxStore) CheckSchema(ctx context.Context) error {
	var installed bool
	err := t.tx.QueryRow(ctx,
		`SELECT to_regclass('textcas_chunks') IS NOT NULL
		    AND to_regclass('textcas_manifests') IS NOT NULL`,
	).Scan(&installed)
	if err != nil {
		return err
	}
	if !installed {
		return ErrSchemaNotInstalled
	}
	return nil
}

// CheckSchema verifies that textcas_chunks and textcas_manifests exist.
func (s *Store) CheckSchema(ctx context.Context) error {
	return NewTxStore(s.db).CheckSchema(ctx)
}

func validateScopeDoc(scopeID, docID string) error {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return err
	}
	if err := textcas.ValidateIdentifier("doc_id", docID); err != nil {
		return err
	}
	return nil
}

func toBigInt(v uint64) (int64, error) {
	if v == 0 || v > math.MaxInt64 {
		return 0, fmt.Errorf("%w: %d", textcas.ErrInvalidVersion, v)
	}
	return int64(v), nil
}

func checkNoNUL(s string) error {
	if strings.IndexByte(s, 0) >= 0 {
		return ErrInvalidNullByte
	}
	return nil
}

func validateNoJSONBNUL(m *textcas.Manifest) error {
	if m.Author != nil {
		if err := checkNoNUL(*m.Author); err != nil {
			return err
		}
	}
	if m.Message != nil {
		if err := checkNoNUL(*m.Message); err != nil {
			return err
		}
	}
	for _, e := range m.Entries {
		if e.Type == textcas.EntryTypeInline {
			if err := checkNoNUL(e.Text); err != nil {
				return err
			}
		}
	}
	return nil
}

func (t *TxStore) lockDocument(ctx context.Context, scopeID, docID string, expected *uint64) (int64, error) {
	if err := validateScopeDoc(scopeID, docID); err != nil {
		return 0, err
	}
	if _, err := t.tx.Exec(ctx,
		`SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))`,
		scopeID, docID,
	); err != nil {
		return 0, err
	}
	// Separate statement after lock acquisition so READ COMMITTED sees the latest committed version.
	var latest int64
	if err := t.tx.QueryRow(ctx,
		`SELECT COALESCE(MAX(version), 0) FROM textcas_manifests
		 WHERE scope_id = $1 AND doc_id = $2`,
		scopeID, docID,
	).Scan(&latest); err != nil {
		return 0, err
	}
	if expected != nil && uint64(latest) != *expected {
		return 0, &VersionConflictError{
			ScopeID:  scopeID,
			DocID:    docID,
			Expected: *expected,
			Actual:   uint64(latest),
		}
	}
	if latest == math.MaxInt64 {
		return 0, errors.New("pgstore: version overflow")
	}
	return latest + 1, nil
}

func (t *TxStore) writeChunksRaw(ctx context.Context, scopeID string, chunks []textcas.ChunkPayload) (int, int, error) {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return 0, 0, err
	}
	if len(chunks) == 0 {
		return 0, 0, nil
	}
	normalized, err := textcas.NormalizeChunksForWrite(textcas.HashAlgSHA256, chunks)
	if err != nil {
		return 0, 0, err
	}

	const batchSize = 500
	totalWritten := 0
	for start := 0; start < len(normalized); start += batchSize {
		end := start + batchSize
		if end > len(normalized) {
			end = len(normalized)
		}
		batch := normalized[start:end]

		var sb strings.Builder
		sb.WriteString(`INSERT INTO textcas_chunks (scope_id, hash, size, body) VALUES `)
		args := make([]any, 0, 1+len(batch)*3)
		args = append(args, scopeID)
		for i, c := range batch {
			if i > 0 {
				sb.WriteString(", ")
			}
			base := 2 + i*3
			fmt.Fprintf(&sb, "($1, $%d, $%d, $%d)", base, base+1, base+2)
			args = append(args, c.Hash, int64(len(c.Bytes)), c.Bytes)
		}
		sb.WriteString(` ON CONFLICT (scope_id, hash) DO NOTHING`)

		affected, err := t.tx.Exec(ctx, sb.String(), args...)
		if err != nil {
			return 0, 0, err
		}
		totalWritten += int(affected)
	}
	return totalWritten, len(normalized) - totalWritten, nil
}

// PutChunks validates, sorts ascending by hash, inserts chunks with ON CONFLICT DO NOTHING,
// and verifies any reused chunks in a fresh statement within the transaction.
func (t *TxStore) PutChunks(ctx context.Context, scopeID string, chunks []textcas.ChunkPayload) (int, error) {
	written, reused, err := t.writeChunksRaw(ctx, scopeID, chunks)
	if err != nil {
		return 0, err
	}
	if reused > 0 {
		normalized, err := textcas.NormalizeChunksForWrite(textcas.HashAlgSHA256, chunks)
		if err != nil {
			return 0, err
		}
		hashes := make([]string, len(normalized))
		for i, c := range normalized {
			hashes[i] = c.Hash
		}
		stored, err := t.GetChunks(ctx, scopeID, hashes)
		if err != nil {
			return 0, err
		}
		if err := compareReadback(normalized, stored); err != nil {
			return 0, err
		}
	}
	return written, nil
}

// GetChunks verified the fresh rows. Compare them to the caller's actual payloads.
func compareReadback(incoming []textcas.ChunkPayload, stored map[string][]byte) error {
	for _, c := range incoming {
		body, ok := stored[c.Hash]
		if !ok {
			return fmt.Errorf("%w: %s", textcas.ErrMissingChunk, c.Hash)
		}
		if !bytes.Equal(body, c.Bytes) {
			return fmt.Errorf("%w: conflicting plaintext for %s", textcas.ErrHashMismatch, c.Hash)
		}
	}
	return nil
}

// GetChunks fetches and cryptographically verifies chunks within scopeID.
func (t *TxStore) GetChunks(ctx context.Context, scopeID string, hashes []string) (map[string][]byte, error) {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return nil, err
	}
	result := make(map[string][]byte, len(hashes))
	if len(hashes) == 0 {
		return result, nil
	}

	// Deduplicate and validate hashes first.
	unique := make([]string, 0, len(hashes))
	seen := make(map[string]struct{}, len(hashes))
	for _, h := range hashes {
		if err := textcas.ValidateHash(h); err != nil {
			return nil, err
		}
		if _, ok := seen[h]; !ok {
			seen[h] = struct{}{}
			unique = append(unique, h)
		}
	}

	const batchSize = 500
	for start := 0; start < len(unique); start += batchSize {
		end := start + batchSize
		if end > len(unique) {
			end = len(unique)
		}
		batch := unique[start:end]

		var sb strings.Builder
		sb.WriteString(`SELECT hash, size, body FROM textcas_chunks WHERE scope_id = $1 AND hash IN (`)
		args := make([]any, 0, 1+len(batch))
		args = append(args, scopeID)
		for i, h := range batch {
			if i > 0 {
				sb.WriteString(", ")
			}
			fmt.Fprintf(&sb, "$%d", i+2)
			args = append(args, h)
		}
		sb.WriteByte(')')

		rows, err := t.tx.Query(ctx, sb.String(), args...)
		if err != nil {
			return nil, err
		}
		for rows.Next() {
			var h string
			var sz int64
			var body []byte
			if err := rows.Scan(&h, &sz, &body); err != nil {
				rows.Close()
				return nil, err
			}
			if sz < 0 {
				rows.Close()
				return nil, fmt.Errorf("%w: negative chunk size %d", textcas.ErrSizeMismatch, sz)
			}
			if _, err := textcas.VerifyChunk(textcas.HashAlgSHA256, h, uint64(sz), body); err != nil {
				rows.Close()
				return nil, err
			}
			cp := make([]byte, len(body))
			copy(cp, body)
			result[h] = cp
		}
		if err := rows.Err(); err != nil {
			rows.Close()
			return nil, err
		}
		rows.Close()
	}
	return result, nil
}

// HasChunk checks whether (scopeID, hash) exists in textcas_chunks.
func (t *TxStore) HasChunk(ctx context.Context, scopeID, hash string) (bool, error) {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return false, err
	}
	if err := textcas.ValidateHash(hash); err != nil {
		return false, err
	}
	var one int
	err := t.tx.QueryRow(ctx,
		`SELECT 1 FROM textcas_chunks WHERE scope_id = $1 AND hash = $2`,
		scopeID, hash,
	).Scan(&one)
	if errors.Is(err, ErrNoRows) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return true, nil
}

// ChunkStats returns the number of unique chunks and total stored bytes for scopeID.
func (t *TxStore) ChunkStats(ctx context.Context, scopeID string) (ChunkStoreStats, error) {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return ChunkStoreStats{}, err
	}
	var cnt, total int64
	if err := t.tx.QueryRow(ctx,
		`SELECT COUNT(*)::bigint, COALESCE(SUM(size), 0)::bigint
		 FROM textcas_chunks WHERE scope_id = $1`,
		scopeID,
	).Scan(&cnt, &total); err != nil {
		return ChunkStoreStats{}, err
	}
	if cnt < 0 {
		cnt = 0
	}
	if total < 0 {
		total = 0
	}
	return ChunkStoreStats{
		UniqueChunks: uint64(cnt),
		StoredBytes:  uint64(total),
	}, nil
}

func decodeManifest(version int64, rawJSON, scopeID, docID string) (*textcas.Manifest, error) {
	var m textcas.Manifest
	if err := json.Unmarshal([]byte(rawJSON), &m); err != nil {
		return nil, err
	}
	if err := m.ValidateStructure(); err != nil {
		return nil, err
	}
	ver := uint64(version)
	if err := m.ValidateIdentity(scopeID, docID, &ver); err != nil {
		return nil, err
	}
	return &m, nil
}

func (t *TxStore) fetchManifest(ctx context.Context, scopeID, docID string, version *uint64) (*textcas.Manifest, error) {
	if err := validateScopeDoc(scopeID, docID); err != nil {
		return nil, err
	}
	var verParam any
	if version != nil {
		v, err := toBigInt(*version)
		if err != nil {
			return nil, err
		}
		verParam = v
	}
	var ver int64
	var raw string
	err := t.tx.QueryRow(ctx,
		`SELECT version, manifest::text FROM textcas_manifests
		 WHERE scope_id = $1 AND doc_id = $2 AND ($3::bigint IS NULL OR version = $3)
		 ORDER BY version DESC LIMIT 1`,
		scopeID, docID, verParam,
	).Scan(&ver, &raw)
	if errors.Is(err, ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return decodeManifest(ver, raw, scopeID, docID)
}

func (t *TxStore) resolveChunks(
	ctx context.Context,
	scopeID string,
	next func(bodies map[string][]byte) ([]string, error),
) (map[string][]byte, error) {
	bodies := make(map[string][]byte)
	for {
		keys, err := next(bodies)
		if err != nil {
			return nil, err
		}
		if len(keys) == 0 {
			return bodies, nil
		}
		fetched, err := t.GetChunks(ctx, scopeID, keys)
		if err != nil {
			return nil, err
		}
		for _, k := range keys {
			v, ok := fetched[k]
			if !ok {
				return nil, fmt.Errorf("%w: %s", textcas.ErrMissingChunk, k)
			}
			bodies[k] = v
		}
	}
}

func (t *TxStore) insertManifest(ctx context.Context, m *textcas.Manifest, next int64, incoming []textcas.ChunkPayload) (*textcas.Manifest, error) {
	var parent *uint64
	var parentArg any
	if next > 1 {
		p := uint64(next - 1)
		parent = &p
		parentArg = next - 1
	}
	m.Schema = textcas.SchemaVersion
	m.Version = uint64(next)
	m.ParentVersion = parent
	if m.Entries == nil {
		m.Entries = []textcas.ManifestEntry{}
	}
	if err := m.ValidateStructure(); err != nil {
		return nil, err
	}
	if err := validateNoJSONBNUL(m); err != nil {
		return nil, err
	}
	// Verify all referenced chunks and recursive tree nodes in a fresh statement before publishing.
	chunks, err := t.resolveChunks(ctx, m.ScopeID, func(bodies map[string][]byte) ([]string, error) {
		return textcas.MissingChunks(m, bodies)
	})
	if err != nil {
		return nil, err
	}
	if err := compareReadback(incoming, chunks); err != nil {
		return nil, err
	}
	if _, err := textcas.VerifyManifestIntegrity(m, chunks); err != nil {
		return nil, err
	}

	var restoredArg any
	if m.RestoredFrom != nil {
		rv, err := toBigInt(*m.RestoredFrom)
		if err != nil {
			return nil, err
		}
		restoredArg = rv
	}
	rawJSON, err := json.Marshal(m)
	if err != nil {
		return nil, err
	}
	if _, err := t.tx.Exec(ctx,
		`INSERT INTO textcas_manifests
		 (scope_id, doc_id, version, parent_version, restored_from, manifest)
		 VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)`,
		m.ScopeID, m.DocID, next, parentArg, restoredArg, string(rawJSON),
	); err != nil {
		return nil, err
	}
	return m, nil
}

// SaveVersion chunks text and atomically writes chunks + Schema 1 manifest inside the transaction.
func (t *TxStore) SaveVersion(ctx context.Context, scopeID, docID, text string, opts SaveOptions) (*SaveResult, error) {
	if !utf8.ValidString(text) {
		return nil, fmt.Errorf("%w: document text is not valid UTF-8", textcas.ErrInvalidUTF8)
	}
	if err := checkNoNUL(text); err != nil {
		return nil, err
	}
	if opts.Author != nil && !utf8.ValidString(*opts.Author) {
		return nil, fmt.Errorf("%w: author is not valid UTF-8", textcas.ErrInvalidUTF8)
	}
	if opts.Message != nil && !utf8.ValidString(*opts.Message) {
		return nil, fmt.Errorf("%w: message is not valid UTF-8", textcas.ErrInvalidUTF8)
	}

	cfg := textcas.DefaultChunkConfig()
	if opts.ChunkConfig != nil {
		cfg = *opts.ChunkConfig
	}
	if cfg.HashAlg == "" {
		cfg.HashAlg = textcas.HashAlgSHA256
	}
	if cfg.Strategy == "" {
		cfg.Strategy = textcas.StrategyMarkdown
	}
	if cfg.HashAlg != textcas.HashAlgSHA256 {
		return nil, fmt.Errorf("%w: %q", textcas.ErrUnsupportedHashAlg, cfg.HashAlg)
	}

	chunked := textcas.ChunkText(text, cfg)
	createdAt := opts.CreatedAt
	if createdAt == "" {
		createdAt = time.Now().UTC().Format(time.RFC3339)
	}

	next, err := t.lockDocument(ctx, scopeID, docID, opts.ExpectedVersion)
	if err != nil {
		return nil, err
	}
	if opts.SkipIfUnchanged && next > 1 {
		latest, err := t.fetchManifest(ctx, scopeID, docID, nil)
		if err != nil {
			return nil, err
		}
		if latest != nil &&
			latest.HashAlg == cfg.HashAlg &&
			latest.TotalBytes == chunked.TotalBytes &&
			latest.ContentHash == chunked.ContentHash {
			stored, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
				return textcas.MissingChunks(latest, bodies)
			})
			if err != nil {
				return nil, err
			}
			previous, err := textcas.ReconstructText(latest, stored)
			if err != nil {
				return nil, err
			}
			if previous != text {
				return nil, fmt.Errorf("%w: conflicting plaintext on unchanged save", textcas.ErrContentHashMismatch)
			}
			return &SaveResult{
				Manifest:      latest,
				ChunksWritten: 0,
				ChunksReused:  0,
				Unchanged:     true,
			}, nil
		}
	}

	written, reused, err := t.writeChunksRaw(ctx, scopeID, chunked.Chunks)
	if err != nil {
		return nil, err
	}
	m := &textcas.Manifest{
		Schema:      textcas.SchemaVersion,
		HashAlg:     cfg.HashAlg,
		ScopeID:     scopeID,
		DocID:       docID,
		CreatedAt:   createdAt,
		Author:      opts.Author,
		Message:     opts.Message,
		TotalBytes:  chunked.TotalBytes,
		ContentHash: chunked.ContentHash,
		Entries:     chunked.Entries,
	}
	saved, err := t.insertManifest(ctx, m, next, chunked.Chunks)
	if err != nil {
		return nil, err
	}
	return &SaveResult{
		Manifest:      saved,
		ChunksWritten: written,
		ChunksReused:  reused,
		Unchanged:     false,
	}, nil
}

// Restore verifies targetVersion and appends a new version reusing its entries and recording restored_from.
func (t *TxStore) Restore(ctx context.Context, scopeID, docID string, targetVersion uint64, opts SaveOptions) (*textcas.Manifest, error) {
	next, err := t.lockDocument(ctx, scopeID, docID, opts.ExpectedVersion)
	if err != nil {
		return nil, err
	}
	src, err := t.fetchManifest(ctx, scopeID, docID, &targetVersion)
	if err != nil {
		return nil, err
	}
	if src == nil {
		return nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: targetVersion}
	}
	createdAt := opts.CreatedAt
	if createdAt == "" {
		createdAt = time.Now().UTC().Format(time.RFC3339)
	}
	msg := opts.Message
	if msg == nil {
		defaultMsg := fmt.Sprintf("restore version %d", targetVersion)
		msg = &defaultMsg
	}
	rf := targetVersion
	m := &textcas.Manifest{
		Schema:       textcas.SchemaVersion,
		HashAlg:      src.HashAlg,
		ScopeID:      src.ScopeID,
		DocID:        src.DocID,
		RestoredFrom: &rf,
		CreatedAt:    createdAt,
		Author:       opts.Author,
		Message:      msg,
		TotalBytes:   src.TotalBytes,
		ContentHash:  src.ContentHash,
		Entries:      src.Entries,
	}
	return t.insertManifest(ctx, m, next, nil)
}

// GetManifest returns the specified version manifest, or nil if not found.
func (t *TxStore) GetManifest(ctx context.Context, scopeID, docID string, version uint64) (*textcas.Manifest, error) {
	return t.fetchManifest(ctx, scopeID, docID, &version)
}

// GetLatestManifest returns the latest version manifest, or nil if not found.
func (t *TxStore) GetLatestManifest(ctx context.Context, scopeID, docID string) (*textcas.Manifest, error) {
	return t.fetchManifest(ctx, scopeID, docID, nil)
}

// GetVersion reconstructs and verifies the exact UTF-8 text of a specific version.
func (t *TxStore) GetVersion(ctx context.Context, scopeID, docID string, version uint64) (string, *textcas.Manifest, error) {
	m, err := t.fetchManifest(ctx, scopeID, docID, &version)
	if err != nil {
		return "", nil, err
	}
	if m == nil {
		return "", nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: version}
	}
	chunks, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
		return textcas.MissingChunks(m, bodies)
	})
	if err != nil {
		return "", nil, err
	}
	text, err := textcas.ReconstructText(m, chunks)
	if err != nil {
		return "", nil, err
	}
	return text, m, nil
}

// GetLatestVersion reconstructs and verifies the exact UTF-8 text of the latest version.
func (t *TxStore) GetLatestVersion(ctx context.Context, scopeID, docID string) (string, *textcas.Manifest, error) {
	m, err := t.fetchManifest(ctx, scopeID, docID, nil)
	if err != nil {
		return "", nil, err
	}
	if m == nil {
		return "", nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: 0}
	}
	chunks, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
		return textcas.MissingChunks(m, bodies)
	})
	if err != nil {
		return "", nil, err
	}
	text, err := textcas.ReconstructText(m, chunks)
	if err != nil {
		return "", nil, err
	}
	return text, m, nil
}

// VerifyVersion verifies structural and cryptographic integrity of a stored version.
func (t *TxStore) VerifyVersion(ctx context.Context, scopeID, docID string, version uint64) (*textcas.VerifyReport, error) {
	m, err := t.fetchManifest(ctx, scopeID, docID, &version)
	if err != nil {
		return nil, err
	}
	if m == nil {
		return nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: version}
	}
	chunks, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
		return textcas.MissingChunks(m, bodies)
	})
	if err != nil {
		return nil, err
	}
	return textcas.VerifyManifestIntegrity(m, chunks)
}

// DiffVersions performs a two-stage diff between two versions, loading only changed chunks/trees.
func (t *TxStore) DiffVersions(
	ctx context.Context,
	scopeID, docID string,
	oldVersion, newVersion uint64,
	opts textcas.DiffOptions,
) (*textcas.DiffResult, error) {
	oldM, err := t.fetchManifest(ctx, scopeID, docID, &oldVersion)
	if err != nil {
		return nil, err
	}
	if oldM == nil {
		return nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: oldVersion}
	}
	newM, err := t.fetchManifest(ctx, scopeID, docID, &newVersion)
	if err != nil {
		return nil, err
	}
	if newM == nil {
		return nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: newVersion}
	}
	plan, err := textcas.PlanDiff(oldM, newM)
	if err != nil {
		return nil, err
	}
	chunks, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
		return plan.MissingHashes(oldM.HashAlg, bodies)
	})
	if err != nil {
		return nil, err
	}
	return textcas.ExecuteDiffWithOptions(oldM, newM, plan, chunks, opts)
}

// DiffAgainstText performs a two-stage draft diff against a stored version, loading only changed base chunks/trees.
func (t *TxStore) DiffAgainstText(
	ctx context.Context,
	scopeID, docID string,
	baseVersion uint64,
	draftText string,
	chunkCfg textcas.ChunkConfig,
	opts textcas.DiffOptions,
) (*textcas.DiffResult, error) {
	if !utf8.ValidString(draftText) {
		return nil, fmt.Errorf("%w: draft text is not valid UTF-8", textcas.ErrInvalidUTF8)
	}
	baseM, err := t.fetchManifest(ctx, scopeID, docID, &baseVersion)
	if err != nil {
		return nil, err
	}
	if baseM == nil {
		return nil, &VersionNotFoundError{ScopeID: scopeID, DocID: docID, Version: baseVersion}
	}
	plan, err := textcas.PlanDiffAgainstText(baseM, draftText, chunkCfg)
	if err != nil {
		return nil, err
	}
	chunks, err := t.resolveChunks(ctx, scopeID, func(bodies map[string][]byte) ([]string, error) {
		return plan.MissingHashes(baseM.HashAlg, bodies)
	})
	if err != nil {
		return nil, err
	}
	return textcas.ExecuteDiffAgainstText(baseM, draftText, plan, chunks, opts)
}

// ListVersions returns all versions of (scopeID, docID) in ascending version order.
func (t *TxStore) ListVersions(ctx context.Context, scopeID, docID string) ([]textcas.VersionSummary, error) {
	if err := validateScopeDoc(scopeID, docID); err != nil {
		return nil, err
	}
	rows, err := t.tx.Query(ctx,
		`SELECT version, manifest::text FROM textcas_manifests
		 WHERE scope_id = $1 AND doc_id = $2 ORDER BY version`,
		scopeID, docID,
	)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var summaries []textcas.VersionSummary
	for rows.Next() {
		var ver int64
		var raw string
		if err := rows.Scan(&ver, &raw); err != nil {
			return nil, err
		}
		m, err := decodeManifest(ver, raw, scopeID, docID)
		if err != nil {
			return nil, err
		}
		summaries = append(summaries, m.Summary())
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return summaries, nil
}

// ListDocuments returns summary rows for every document in scopeID ordered by doc_id.
func (t *TxStore) ListDocuments(ctx context.Context, scopeID string) ([]DocumentSummary, error) {
	if err := textcas.ValidateIdentifier("scope_id", scopeID); err != nil {
		return nil, err
	}
	rows, err := t.tx.Query(ctx,
		`SELECT m.doc_id, m.version, m.manifest::text, c.cnt::bigint
		 FROM textcas_manifests m
		 JOIN (
		     SELECT doc_id, MAX(version) AS max_ver, COUNT(*) AS cnt
		     FROM textcas_manifests
		     WHERE scope_id = $1
		     GROUP BY doc_id
		 ) c ON m.doc_id = c.doc_id AND m.version = c.max_ver
		 WHERE m.scope_id = $1
		 ORDER BY m.doc_id ASC`,
		scopeID,
	)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var docs []DocumentSummary
	for rows.Next() {
		var docID string
		var ver int64
		var raw string
		var cnt int64
		if err := rows.Scan(&docID, &ver, &raw, &cnt); err != nil {
			return nil, err
		}
		m, err := decodeManifest(ver, raw, scopeID, docID)
		if err != nil {
			return nil, err
		}
		if cnt < 0 {
			cnt = 0
		}
		docs = append(docs, DocumentSummary{
			ScopeID:       m.ScopeID,
			DocID:         m.DocID,
			LatestVersion: m.Version,
			VersionCount:  uint64(cnt),
			TotalBytes:    m.TotalBytes,
			ContentHash:   m.ContentHash,
			UpdatedAt:     m.CreatedAt,
			Author:        m.Author,
			Message:       m.Message,
		})
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return docs, nil
}

// --- Store convenience methods (pool/DB-backed with automatic READ COMMITTED transactions) ---

func (s *Store) SaveVersion(ctx context.Context, scopeID, docID, text string, opts SaveOptions) (*SaveResult, error) {
	var res *SaveResult
	err := s.runner.RunInReadCommittedTx(ctx, func(tx DBTX) error {
		var err error
		res, err = NewTxStore(tx).SaveVersion(ctx, scopeID, docID, text, opts)
		return err
	})
	return res, err
}

func (s *Store) Restore(ctx context.Context, scopeID, docID string, targetVersion uint64, opts SaveOptions) (*textcas.Manifest, error) {
	var m *textcas.Manifest
	err := s.runner.RunInReadCommittedTx(ctx, func(tx DBTX) error {
		var err error
		m, err = NewTxStore(tx).Restore(ctx, scopeID, docID, targetVersion, opts)
		return err
	})
	return m, err
}

func (s *Store) PutChunks(ctx context.Context, scopeID string, chunks []textcas.ChunkPayload) (int, error) {
	var n int
	err := s.runner.RunInReadCommittedTx(ctx, func(tx DBTX) error {
		var err error
		n, err = NewTxStore(tx).PutChunks(ctx, scopeID, chunks)
		return err
	})
	return n, err
}

func (s *Store) GetChunks(ctx context.Context, scopeID string, hashes []string) (map[string][]byte, error) {
	return NewTxStore(s.db).GetChunks(ctx, scopeID, hashes)
}

func (s *Store) HasChunk(ctx context.Context, scopeID, hash string) (bool, error) {
	return NewTxStore(s.db).HasChunk(ctx, scopeID, hash)
}

func (s *Store) ChunkStats(ctx context.Context, scopeID string) (ChunkStoreStats, error) {
	return NewTxStore(s.db).ChunkStats(ctx, scopeID)
}

func (s *Store) GetManifest(ctx context.Context, scopeID, docID string, version uint64) (*textcas.Manifest, error) {
	return NewTxStore(s.db).GetManifest(ctx, scopeID, docID, version)
}

func (s *Store) GetLatestManifest(ctx context.Context, scopeID, docID string) (*textcas.Manifest, error) {
	return NewTxStore(s.db).GetLatestManifest(ctx, scopeID, docID)
}

func (s *Store) GetVersion(ctx context.Context, scopeID, docID string, version uint64) (string, *textcas.Manifest, error) {
	return NewTxStore(s.db).GetVersion(ctx, scopeID, docID, version)
}

func (s *Store) GetLatestVersion(ctx context.Context, scopeID, docID string) (string, *textcas.Manifest, error) {
	return NewTxStore(s.db).GetLatestVersion(ctx, scopeID, docID)
}

func (s *Store) VerifyVersion(ctx context.Context, scopeID, docID string, version uint64) (*textcas.VerifyReport, error) {
	return NewTxStore(s.db).VerifyVersion(ctx, scopeID, docID, version)
}

func (s *Store) DiffVersions(ctx context.Context, scopeID, docID string, oldVersion, newVersion uint64, opts textcas.DiffOptions) (*textcas.DiffResult, error) {
	return NewTxStore(s.db).DiffVersions(ctx, scopeID, docID, oldVersion, newVersion, opts)
}

func (s *Store) DiffAgainstText(ctx context.Context, scopeID, docID string, baseVersion uint64, draftText string, chunkCfg textcas.ChunkConfig, opts textcas.DiffOptions) (*textcas.DiffResult, error) {
	return NewTxStore(s.db).DiffAgainstText(ctx, scopeID, docID, baseVersion, draftText, chunkCfg, opts)
}

func (s *Store) ListVersions(ctx context.Context, scopeID, docID string) ([]textcas.VersionSummary, error) {
	return NewTxStore(s.db).ListVersions(ctx, scopeID, docID)
}

func (s *Store) ListDocuments(ctx context.Context, scopeID string) ([]DocumentSummary, error) {
	return NewTxStore(s.db).ListDocuments(ctx, scopeID)
}
