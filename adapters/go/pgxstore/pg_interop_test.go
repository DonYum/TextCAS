package pgxstore_test

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	textcas "github.com/DonYum/TextCAS/adapters/go"
	"github.com/DonYum/TextCAS/adapters/go/pgstore"
	"github.com/DonYum/TextCAS/adapters/go/pgxstore"
	"github.com/DonYum/TextCAS/adapters/go/sqlstore"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
	_ "github.com/jackc/pgx/v5/stdlib"
)

func requirePG(t *testing.T) string {
	t.Helper()
	dsn := os.Getenv("TEXTCAS_TEST_PG")
	if dsn == "" {
		t.Skip("TEXTCAS_TEST_PG not set; skipping PostgreSQL integration test")
	}
	return dsn
}

func uniqueScope(prefix string) string {
	return fmt.Sprintf("%s-%d", prefix, time.Now().UnixNano())
}

func ensureBizTable(t *testing.T, ctx context.Context, dsn string) {
	t.Helper()
	adminDSN := os.Getenv("TEXTCAS_TEST_ADMIN")
	if adminDSN == "" {
		adminDSN = dsn
	}
	conn, err := pgx.Connect(ctx, adminDSN)
	if err != nil {
		t.Fatalf("connect admin pg: %v", err)
	}
	defer conn.Close(ctx)
	_, err = conn.Exec(ctx, `
		CREATE TABLE IF NOT EXISTS textcas_go_biz_docs (
			scope_id text NOT NULL,
			doc_id text NOT NULL,
			title text NOT NULL,
			PRIMARY KEY (scope_id, doc_id)
		)
	`)
	if err != nil {
		t.Fatalf("create business table: %v", err)
	}
	_, _ = conn.Exec(ctx, `GRANT SELECT, INSERT, UPDATE, DELETE ON textcas_go_biz_docs TO PUBLIC`)
}

func TestPgxTxSharedRollbackAndCommit(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()
	ensureBizTable(t, ctx, dsn)

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()

	store := pgxstore.New(pool)
	if err := store.CheckSchema(ctx); err != nil {
		t.Fatalf("CheckSchema: %v", err)
	}

	scope := uniqueScope("go-pgx-tx")
	docID := "charter"
	longBody := "# Charter\n\n" + strings.Repeat("同事务回滚验证段落：业务表与 TextCAS 内容块必须原子回滚。", 12) + "\n"

	// 1. Write business row + TextCAS version inside the SAME pgx.Tx, then Rollback!
	tx, err := pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
	if err != nil {
		t.Fatalf("BeginTx: %v", err)
	}
	if _, err := tx.Exec(ctx,
		`INSERT INTO textcas_go_biz_docs (scope_id, doc_id, title) VALUES ($1, $2, $3)`,
		scope, docID, "rolled-back",
	); err != nil {
		_ = tx.Rollback(ctx)
		t.Fatalf("insert business row: %v", err)
	}
	v0 := uint64(0)
	res, err := pgxstore.WrapTx(tx).SaveVersion(ctx, scope, docID, longBody, pgstore.SaveOptions{
		ExpectedVersion: &v0,
	})
	if err != nil {
		_ = tx.Rollback(ctx)
		t.Fatalf("SaveVersion in pgx.Tx: %v", err)
	}
	if res.ChunksWritten == 0 {
		_ = tx.Rollback(ctx)
		t.Fatalf("expected at least 1 chunk written, got 0")
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatalf("Rollback: %v", err)
	}

	// Verify neither business row nor TextCAS manifest/chunks survived rollback.
	var bizCount int
	if err := pool.QueryRow(ctx,
		`SELECT COUNT(*) FROM textcas_go_biz_docs WHERE scope_id = $1 AND doc_id = $2`,
		scope, docID,
	).Scan(&bizCount); err != nil {
		t.Fatalf("query business count: %v", err)
	}
	if bizCount != 0 {
		t.Fatalf("expected 0 business rows after rollback, got %d", bizCount)
	}
	if m, err := store.GetLatestManifest(ctx, scope, docID); err != nil || m != nil {
		t.Fatalf("expected nil manifest after rollback, got m=%+v err=%v", m, err)
	}
	stats, err := store.ChunkStats(ctx, scope)
	if err != nil {
		t.Fatalf("ChunkStats: %v", err)
	}
	if stats.UniqueChunks != 0 {
		t.Fatalf("expected 0 chunks in scope after rollback, got %d", stats.UniqueChunks)
	}

	// 2. Write business row + TextCAS version inside the SAME pgx.Tx, then Commit!
	tx2, err := pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
	if err != nil {
		t.Fatalf("BeginTx #2: %v", err)
	}
	if _, err := tx2.Exec(ctx,
		`INSERT INTO textcas_go_biz_docs (scope_id, doc_id, title) VALUES ($1, $2, $3)`,
		scope, docID, "committed",
	); err != nil {
		_ = tx2.Rollback(ctx)
		t.Fatalf("insert business row #2: %v", err)
	}
	res2, err := pgxstore.WrapTx(tx2).SaveVersion(ctx, scope, docID, longBody, pgstore.SaveOptions{
		ExpectedVersion: &v0,
	})
	if err != nil {
		_ = tx2.Rollback(ctx)
		t.Fatalf("SaveVersion #2: %v", err)
	}
	if err := tx2.Commit(ctx); err != nil {
		t.Fatalf("Commit #2: %v", err)
	}

	if err := pool.QueryRow(ctx,
		`SELECT COUNT(*) FROM textcas_go_biz_docs WHERE scope_id = $1 AND doc_id = $2`,
		scope, docID,
	).Scan(&bizCount); err != nil {
		t.Fatalf("query business count #2: %v", err)
	}
	if bizCount != 1 {
		t.Fatalf("expected 1 business row after commit, got %d", bizCount)
	}
	gotText, gotManifest, err := store.GetVersion(ctx, scope, docID, res2.Manifest.Version)
	if err != nil {
		t.Fatalf("GetVersion after commit: %v", err)
	}
	if gotText != longBody || gotManifest.Version != 1 {
		t.Fatalf("unexpected committed text/version")
	}
	if _, err := store.VerifyVersion(ctx, scope, docID, 1); err != nil {
		t.Fatalf("VerifyVersion: %v", err)
	}
}

func TestSQLTxSharedRollbackAndCommit(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()
	ensureBizTable(t, ctx, dsn)

	db, err := sql.Open("pgx", dsn)
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	defer db.Close()

	store := sqlstore.New(db)
	scope := uniqueScope("go-sql-tx")
	docID := "sql-doc"
	body := "# SQL Tx\n\n" + strings.Repeat("标准库 database/sql 事务原子性测试数据。", 15) + "\n"

	// 1. Rollback *sql.Tx
	tx, err := db.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
	if err != nil {
		t.Fatalf("BeginTx: %v", err)
	}
	if _, err := tx.ExecContext(ctx,
		`INSERT INTO textcas_go_biz_docs (scope_id, doc_id, title) VALUES ($1, $2, $3)`,
		scope, docID, "sql-rollback",
	); err != nil {
		_ = tx.Rollback()
		t.Fatalf("insert biz row: %v", err)
	}
	v0 := uint64(0)
	if _, err := sqlstore.WrapTx(tx).SaveVersion(ctx, scope, docID, body, pgstore.SaveOptions{
		ExpectedVersion: &v0,
	}); err != nil {
		_ = tx.Rollback()
		t.Fatalf("SaveVersion in *sql.Tx: %v", err)
	}
	if err := tx.Rollback(); err != nil {
		t.Fatalf("Rollback: %v", err)
	}
	if m, err := store.GetLatestManifest(ctx, scope, docID); err != nil || m != nil {
		t.Fatalf("expected nil manifest after *sql.Tx rollback, got %+v err=%v", m, err)
	}

	// 2. Commit *sql.Tx
	tx2, err := db.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
	if err != nil {
		t.Fatalf("BeginTx #2: %v", err)
	}
	if _, err := tx2.ExecContext(ctx,
		`INSERT INTO textcas_go_biz_docs (scope_id, doc_id, title) VALUES ($1, $2, $3)`,
		scope, docID, "sql-commit",
	); err != nil {
		_ = tx2.Rollback()
		t.Fatalf("insert biz row #2: %v", err)
	}
	if _, err := sqlstore.WrapTx(tx2).SaveVersion(ctx, scope, docID, body, pgstore.SaveOptions{
		ExpectedVersion: &v0,
	}); err != nil {
		_ = tx2.Rollback()
		t.Fatalf("SaveVersion #2: %v", err)
	}
	if err := tx2.Commit(); err != nil {
		t.Fatalf("Commit #2: %v", err)
	}
	got, _, err := store.GetLatestVersion(ctx, scope, docID)
	if err != nil {
		t.Fatalf("GetLatestVersion: %v", err)
	}
	if got != body {
		t.Fatalf("reconstructed mismatch after *sql.Tx commit")
	}
}

func TestOptimisticLockingSkipUnchangedRestoreAndDiff(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()

	store := pgxstore.New(pool)
	scope := uniqueScope("go-occ")
	docID := "occ-doc"

	p1 := strings.Repeat("第一段保持不变以验证两阶段跳过未改动块。", 12) + "\n\n"
	p2v1 := strings.Repeat("第二段 v1 内容用于测试乐观锁与 Diff。", 12) + "\n"
	p2v2 := strings.Repeat("第二段 v2 已更新并保留审计历史。", 12) + "\n"
	docV1 := "# 标题\n\n" + p1 + p2v1
	docV2 := "# 标题\n\n" + p1 + p2v2

	v0 := uint64(0)
	r1, err := store.SaveVersion(ctx, scope, docID, docV1, pgstore.SaveOptions{ExpectedVersion: &v0})
	if err != nil {
		t.Fatalf("save v1: %v", err)
	}
	if r1.Manifest.Version != 1 || r1.Unchanged {
		t.Fatalf("unexpected v1 result: %+v", r1)
	}

	// SkipIfUnchanged with stale expected_version=0 MUST still return VersionConflictError.
	_, err = store.SaveVersion(ctx, scope, docID, docV1, pgstore.SaveOptions{
		ExpectedVersion: &v0,
		SkipIfUnchanged: true,
	})
	var conflict *pgstore.VersionConflictError
	if !errors.As(err, &conflict) || conflict.Expected != 0 || conflict.Actual != 1 {
		t.Fatalf("expected VersionConflictError(0,1), got %v", err)
	}

	// SkipIfUnchanged with current expected_version=1 returns Unchanged=true and 0 chunk writes.
	v1 := uint64(1)
	rSkip, err := store.SaveVersion(ctx, scope, docID, docV1, pgstore.SaveOptions{
		ExpectedVersion: &v1,
		SkipIfUnchanged: true,
	})
	if err != nil {
		t.Fatalf("skip unchanged save: %v", err)
	}
	if !rSkip.Unchanged || rSkip.Manifest.Version != 1 || rSkip.ChunksWritten != 0 {
		t.Fatalf("expected unchanged v1 with 0 chunks written, got %+v", rSkip)
	}

	// Concurrent writers racing on expected_version=1 -> exactly 1 wins.
	const workers = 4
	var wg sync.WaitGroup
	var mu sync.Mutex
	wins := 0
	conflicts := 0
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			_, err := store.SaveVersion(ctx, scope, docID, docV2, pgstore.SaveOptions{
				ExpectedVersion: &v1,
			})
			mu.Lock()
			defer mu.Unlock()
			if err == nil {
				wins++
			} else if errors.Is(err, pgstore.ErrVersionConflict) {
				conflicts++
			} else {
				t.Errorf("worker %d unexpected error: %v", idx, err)
			}
		}(i)
	}
	wg.Wait()
	if wins != 1 || conflicts != workers-1 {
		t.Fatalf("expected 1 win and %d conflicts, got wins=%d conflicts=%d", workers-1, wins, conflicts)
	}

	// Two-stage diff skips unchanged chunk p1.
	ctxLines := 1
	diffRes, err := store.DiffVersions(ctx, scope, docID, 1, 2, textcas.DiffOptions{
		ContextLines: &ctxLines,
		InlineDiff:   true,
	})
	if err != nil {
		t.Fatalf("DiffVersions: %v", err)
	}
	if diffRes.Stats.SkippedChunks != 1 || diffRes.Stats.LoadedChunks != 2 {
		t.Fatalf("unexpected diff stats: %+v", diffRes.Stats)
	}

	// Restore v1 -> v3.
	v2 := uint64(2)
	restored, err := store.Restore(ctx, scope, docID, 1, pgstore.SaveOptions{ExpectedVersion: &v2})
	if err != nil {
		t.Fatalf("Restore: %v", err)
	}
	if restored.Version != 3 || restored.RestoredFrom == nil || *restored.RestoredFrom != 1 {
		t.Fatalf("unexpected restored manifest: %+v", restored)
	}

	versions, err := store.ListVersions(ctx, scope, docID)
	if err != nil || len(versions) != 3 {
		t.Fatalf("expected 3 versions, got len=%d err=%v", len(versions), err)
	}
	docs, err := store.ListDocuments(ctx, scope)
	if err != nil || len(docs) != 1 || docs[0].LatestVersion != 3 {
		t.Fatalf("unexpected ListDocuments: %+v err=%v", docs, err)
	}
}

func TestInvalidUTF8RejectedWithNoWrites(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()
	pgxSt := pgxstore.New(pool)

	sqlDB, err := sql.Open("pgx", dsn)
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	defer sqlDB.Close()
	sqlSt := sqlstore.New(sqlDB)

	cases := []struct {
		name string
		text string
		cfg  *textcas.ChunkConfig
	}{
		{
			name: "inline_0xff",
			text: string([]byte{0xff}),
			cfg:  nil,
		},
		{
			name: "chunk_threshold_0",
			text: string([]byte{0xff}),
			cfg:  &textcas.ChunkConfig{InlineThreshold: 0},
		},
		{
			name: "chunk_over_256_bytes",
			text: strings.Repeat("a", 300) + string([]byte{0xff}),
			cfg:  nil,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			scope := uniqueScope("go-bad-utf8-" + tc.name)
			docID := "doc"

			// Test inside caller-owned pgx.Tx
			tx, err := pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
			if err != nil {
				t.Fatalf("pgx BeginTx: %v", err)
			}
			_, err = pgxstore.WrapTx(tx).SaveVersion(ctx, scope, docID, tc.text, pgstore.SaveOptions{
				ChunkConfig: tc.cfg,
			})
			if !errors.Is(err, textcas.ErrInvalidUTF8) {
				_ = tx.Rollback(ctx)
				t.Fatalf("pgx.Tx expected ErrInvalidUTF8, got %v", err)
			}
			if err := tx.Commit(ctx); err != nil {
				t.Fatalf("pgx Commit after rejected write: %v", err)
			}

			// Test inside caller-owned *sql.Tx
			sqlTx, err := sqlDB.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
			if err != nil {
				t.Fatalf("sql BeginTx: %v", err)
			}
			_, err = sqlstore.WrapTx(sqlTx).SaveVersion(ctx, scope, docID, tc.text, pgstore.SaveOptions{
				ChunkConfig: tc.cfg,
			})
			if !errors.Is(err, textcas.ErrInvalidUTF8) {
				_ = sqlTx.Rollback()
				t.Fatalf("*sql.Tx expected ErrInvalidUTF8, got %v", err)
			}
			if err := sqlTx.Commit(); err != nil {
				t.Fatalf("sql Commit after rejected write: %v", err)
			}

			// Assert zero manifests and zero chunks were written.
			if m, err := pgxSt.GetLatestManifest(ctx, scope, docID); err != nil || m != nil {
				t.Fatalf("expected nil manifest after invalid UTF-8 rejection, got m=%+v err=%v", m, err)
			}
			stats, err := sqlSt.ChunkStats(ctx, scope)
			if err != nil {
				t.Fatalf("ChunkStats: %v", err)
			}
			if stats.UniqueChunks != 0 {
				t.Fatalf("expected 0 chunks written after invalid UTF-8 rejection, got %d", stats.UniqueChunks)
			}
		})
	}
}

func TestSkipIfUnchangedWithDefaultHashAlg(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()
	store := pgxstore.New(pool)

	scope := uniqueScope("go-skip-default-alg")
	docID := "doc"
	text := "# Heading\n\n" + strings.Repeat("重复保存测试段落内容。", 10) + "\n"
	// Deliberately omit HashAlg (zero value "") to verify default sha256 normalization.
	cfg := textcas.ChunkConfig{InlineThreshold: 100}

	r1, err := store.SaveVersion(ctx, scope, docID, text, pgstore.SaveOptions{
		SkipIfUnchanged: true,
		ChunkConfig:     &cfg,
	})
	if err != nil {
		t.Fatalf("first save: %v", err)
	}
	if r1.Manifest.Version != 1 || r1.Unchanged {
		t.Fatalf("expected fresh v1, got %+v", r1)
	}

	r2, err := store.SaveVersion(ctx, scope, docID, text, pgstore.SaveOptions{
		SkipIfUnchanged: true,
		ChunkConfig:     &cfg,
	})
	if err != nil {
		t.Fatalf("second save: %v", err)
	}
	if !r2.Unchanged || r2.Manifest.Version != 1 || r2.ChunksWritten != 0 {
		t.Fatalf("expected unchanged v1 with 0 chunks written when HashAlg omitted, got %+v", r2)
	}

	versions, err := store.ListVersions(ctx, scope, docID)
	if err != nil || len(versions) != 1 {
		t.Fatalf("expected exactly 1 version, got len=%d err=%v", len(versions), err)
	}
}

func TestTreeManifestReadVerifyDiffInPostgres(t *testing.T) {
	dsn := requirePG(t)
	ctx := context.Background()

	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "spec", "vectors", "v1-trees.json"))
	if err != nil {
		t.Fatalf("read v1-trees.json: %v", err)
	}
	var fixture struct {
		Text  string            `json:"text"`
		Blobs map[string]string `json:"blobs"`
		Cases []struct {
			Name     string           `json:"name"`
			Manifest textcas.Manifest `json:"manifest"`
			Error    *string          `json:"error"`
		} `json:"cases"`
	}
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("unmarshal v1-trees.json: %v", err)
	}

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()
	store := pgxstore.New(pool)

	scope := uniqueScope("go-pg-tree")
	docID := "nested-shared"
	var chunks []textcas.ChunkPayload
	for h, body := range fixture.Blobs {
		chunks = append(chunks, textcas.ChunkPayload{Hash: h, Bytes: []byte(body)})
	}
	if _, err := store.PutChunks(ctx, scope, chunks); err != nil {
		t.Fatalf("PutChunks tree blobs: %v", err)
	}

	// Insert the valid nested_shared tree manifest directly as v1.
	m := fixture.Cases[0].Manifest
	m.ScopeID = scope
	m.DocID = docID
	mJSON, err := json.Marshal(&m)
	if err != nil {
		t.Fatalf("marshal tree manifest: %v", err)
	}
	if _, err := pool.Exec(ctx,
		`INSERT INTO textcas_manifests (scope_id, doc_id, version, parent_version, restored_from, manifest)
		 VALUES ($1, $2, 1, NULL, NULL, $3::text::jsonb)`,
		scope, docID, string(mJSON),
	); err != nil {
		t.Fatalf("insert tree manifest: %v", err)
	}

	gotText, _, err := store.GetVersion(ctx, scope, docID, 1)
	if err != nil {
		t.Fatalf("GetVersion on tree manifest: %v", err)
	}
	if gotText != fixture.Text {
		t.Fatalf("tree GetVersion text mismatch: got %q want %q", gotText, fixture.Text)
	}
	report, err := store.VerifyVersion(ctx, scope, docID, 1)
	if err != nil {
		t.Fatalf("VerifyVersion on tree manifest: %v", err)
	}
	if report.UniqueChunksVerified != 4 || report.ChunkEntries != 4 {
		t.Fatalf("unexpected tree verify report: %+v", report)
	}

	// Save v2 with plain text and run two-stage DiffVersions (tree v1 -> flat v2) & DiffAgainstText.
	v1 := uint64(1)
	v2Text := "甲🙂b\r\n甲🙂a\r\n"
	if _, err := store.SaveVersion(ctx, scope, docID, v2Text, pgstore.SaveOptions{
		ExpectedVersion: &v1,
	}); err != nil {
		t.Fatalf("save v2 over tree v1: %v", err)
	}
	diffRes, err := store.DiffVersions(ctx, scope, docID, 1, 2, textcas.DiffOptions{})
	if err != nil {
		t.Fatalf("DiffVersions tree -> flat: %v", err)
	}
	unified := textcas.FormatUnifiedDiff(diffRes)
	if !strings.Contains(unified, "-甲🙂a\r\n") || !strings.Contains(unified, "+甲🙂b\r\n") {
		t.Fatalf("unexpected tree->flat diff:\n%s", unified)
	}

	draftRes, err := store.DiffAgainstText(ctx, scope, docID, 1, v2Text, textcas.DefaultChunkConfig(), textcas.DiffOptions{})
	if err != nil {
		t.Fatalf("DiffAgainstText on tree v1: %v", err)
	}
	if draftRes.Stats.AddedLines != 1 || draftRes.Stats.DeletedLines != 1 {
		t.Fatalf("unexpected draft diff stats on tree v1: %+v", draftRes.Stats)
	}
}

type interopCase struct {
	Name            string                `json:"name"`
	Strategy        textcas.ChunkStrategy `json:"strategy"`
	InlineThreshold int                   `json:"inline_threshold"`
	ExpectedText    string                `json:"expected_text"`
	Manifest        textcas.Manifest      `json:"manifest"`
	Chunks          map[string]string     `json:"chunks"`
}

func findTextCasCLI(t *testing.T) string {
	t.Helper()
	if bin := os.Getenv("TEXTCAS_CLI_BIN"); bin != "" {
		return bin
	}
	candidate := filepath.Join("..", "..", "..", "target", "debug", "textcas")
	if _, err := os.Stat(candidate); err == nil {
		abs, _ := filepath.Abs(candidate)
		return abs
	}
	t.Skip("TEXTCAS_CLI_BIN not set and target/debug/textcas not found; skipping Rust CLI interop test")
	return ""
}

func runCLI(t *testing.T, cli, dsn, scope string, stdin []byte, expectConflict bool, args ...string) []byte {
	t.Helper()
	fullArgs := append([]string{"--backend", "postgres", "--store", dsn, "--scope", scope}, args...)
	cmd := exec.Command(cli, fullArgs...)
	if len(stdin) > 0 {
		cmd.Stdin = bytes.NewReader(stdin)
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	if expectConflict {
		var exitErr *exec.ExitError
		if !errors.As(err, &exitErr) || exitErr.ExitCode() != 3 {
			t.Fatalf("expected CLI exit code 3 (conflict), got err=%v stderr=%s", err, stderr.String())
		}
		return stdout.Bytes()
	}
	if err != nil {
		t.Fatalf("textcas %v failed: %v\nstderr: %s", args, err, stderr.String())
	}
	return stdout.Bytes()
}

func TestBidirectionalRustCLIGoInterop(t *testing.T) {
	dsn := requirePG(t)
	cli := findTextCasCLI(t)
	ctx := context.Background()

	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "spec", "vectors", "v1-interop.json"))
	if err != nil {
		t.Fatalf("read v1-interop.json: %v", err)
	}
	var cases []interopCase
	if err := json.Unmarshal(raw, &cases); err != nil {
		t.Fatalf("unmarshal v1-interop.json: %v", err)
	}

	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		t.Fatalf("pgxpool.New: %v", err)
	}
	defer pool.Close()
	pgxSt := pgxstore.New(pool)

	sqlDB, err := sql.Open("pgx", dsn)
	if err != nil {
		t.Fatalf("sql.Open: %v", err)
	}
	defer sqlDB.Close()
	sqlSt := sqlstore.New(sqlDB)

	goScope := uniqueScope("interop-go")
	rustScope := uniqueScope("interop-rust")

	for idx, tc := range cases {
		t.Run(tc.Name, func(t *testing.T) {
			cfg := textcas.ChunkConfig{
				Strategy:        tc.Strategy,
				InlineThreshold: tc.InlineThreshold,
				HashAlg:         textcas.HashAlgSHA256,
			}
			v0 := uint64(0)
			v1 := uint64(1)

			// Direction 1: Go writes (alternating pgx.Tx and *sql.Tx) -> Rust CLI reads & verifies!
			if idx%2 == 0 {
				tx, err := pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
				if err != nil {
					t.Fatalf("pgx BeginTx: %v", err)
				}
				if _, err := pgxstore.WrapTx(tx).SaveVersion(ctx, goScope, tc.Name, tc.ExpectedText, pgstore.SaveOptions{
					ExpectedVersion: &v0,
					ChunkConfig:     &cfg,
				}); err != nil {
					_ = tx.Rollback(ctx)
					t.Fatalf("Go pgx.Tx save: %v", err)
				}
				if err := tx.Commit(ctx); err != nil {
					t.Fatalf("pgx Commit: %v", err)
				}
			} else {
				tx, err := sqlDB.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
				if err != nil {
					t.Fatalf("sql BeginTx: %v", err)
				}
				if _, err := sqlstore.WrapTx(tx).SaveVersion(ctx, goScope, tc.Name, tc.ExpectedText, pgstore.SaveOptions{
					ExpectedVersion: &v0,
					ChunkConfig:     &cfg,
				}); err != nil {
					_ = tx.Rollback()
					t.Fatalf("Go *sql.Tx save: %v", err)
				}
				if err := tx.Commit(); err != nil {
					t.Fatalf("sql Commit: %v", err)
				}
			}

			rustOut := runCLI(t, cli, dsn, goScope, nil, false, "get", tc.Name)
			if string(rustOut) != tc.ExpectedText {
				t.Fatalf("Rust CLI read of Go write mismatch:\ngot:  %q\nwant: %q", string(rustOut), tc.ExpectedText)
			}
			runCLI(t, cli, dsn, goScope, nil, false, "verify", tc.Name)
			// Rust CLI conflict check + restore -> Go reads v2 back.
			runCLI(t, cli, dsn, goScope, []byte("stale"), true, "save", tc.Name, "--expected-version", "0")
			runCLI(t, cli, dsn, goScope, nil, false, "restore", tc.Name, "1", "--expected-version", "1")
			goV2Text, goV2M, err := pgxSt.GetVersion(ctx, goScope, tc.Name, 2)
			if err != nil {
				t.Fatalf("Go read of Rust-restored v2: %v", err)
			}
			if goV2Text != tc.ExpectedText || goV2M.RestoredFrom == nil || *goV2M.RestoredFrom != 1 {
				t.Fatalf("Go read of Rust-restored v2 mismatch")
			}

			// Direction 2: Rust CLI writes -> Go reads via BOTH pgxstore and sqlstore, verifies & restores!
			runCLI(t, cli, dsn, rustScope, []byte(tc.ExpectedText), false,
				"--strategy", string(tc.Strategy),
				"--inline-threshold", fmt.Sprintf("%d", tc.InlineThreshold),
				"save", tc.Name, "--expected-version", "0",
			)

			pgxText, pgxM, err := pgxSt.GetVersion(ctx, rustScope, tc.Name, 1)
			if err != nil {
				t.Fatalf("pgxstore.GetVersion(Rust write): %v", err)
			}
			if pgxText != tc.ExpectedText {
				t.Fatalf("pgxstore text mismatch: got %q want %q", pgxText, tc.ExpectedText)
			}
			if !reflect.DeepEqual(pgxM.Entries, tc.Manifest.Entries) {
				t.Fatalf("entries mismatch: got %+v want %+v", pgxM.Entries, tc.Manifest.Entries)
			}
			if _, err := pgxSt.VerifyVersion(ctx, rustScope, tc.Name, 1); err != nil {
				t.Fatalf("pgxstore.VerifyVersion: %v", err)
			}

			sqlText, _, err := sqlSt.GetLatestVersion(ctx, rustScope, tc.Name)
			if err != nil || sqlText != tc.ExpectedText {
				t.Fatalf("sqlstore.GetLatestVersion(Rust write) mismatch: err=%v", err)
			}

			// Go restores Rust-written doc to v2 -> Rust CLI reads & verifies v2!
			if _, err := pgxSt.Restore(ctx, rustScope, tc.Name, 1, pgstore.SaveOptions{
				ExpectedVersion: &v1,
			}); err != nil {
				t.Fatalf("Go Restore of Rust doc: %v", err)
			}
			rustV2 := runCLI(t, cli, dsn, rustScope, nil, false, "get", tc.Name, "--version", "2")
			if string(rustV2) != tc.ExpectedText {
				t.Fatalf("Rust CLI read of Go-restored v2 mismatch")
			}
			runCLI(t, cli, dsn, rustScope, nil, false, "verify", tc.Name, "--version", "2")
		})
	}
}
