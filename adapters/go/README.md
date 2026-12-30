# TextCAS Official Go Adapter (`adapters/go/`)

Zero-CGO, specification-compliant Go module implementing TextCAS v0.1 (Schema 1) with clean package separation:

- **`github.com/DonYum/TextCAS/adapters/go` (`package textcas`)**: Pure Go standard library core (zero external dependencies) — `ChunkText`, `ReconstructText`, `VerifyChunk`, `VerifyManifestIntegrity`, `RequiredChunkHashes`, `PlanDiff`, `ExecuteDiff`, `ExecuteDiffWithOptions`, `PlanDiffAgainstText`, `ExecuteDiffAgainstText`, and `FormatUnifiedDiff`.
- **`github.com/DonYum/TextCAS/adapters/go/pgstore`**: Pure stdlib PostgreSQL protocol (`spec/postgres.sql` & `spec/README.md §8`) over a minimal `DBTX` interface (`pg_advisory_xact_lock`, optimistic `expected_version`, `skip_if_unchanged`, ascending hash chunk writes, and post-conflict verification).
- **`github.com/DonYum/TextCAS/adapters/go/sqlstore`**: Zero-dependency `*sql.DB` / `*sql.Tx` adapter (`sqlstore.WrapTx(tx)` reuses the caller's transaction).
- **`github.com/DonYum/TextCAS/adapters/go/pgxstore`**: First-class `github.com/jackc/pgx/v5` adapter (`pgxstore.WrapTx(tx)` reuses the caller's `pgx.Tx` so TextCAS chunks and manifests commit or roll back atomically with business tables).

## Usage (Shared Caller Transaction)

```go
tx, err := pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
if err != nil {
    return err
}
defer tx.Rollback(ctx)

// 1. Update business table inside caller's pgx.Tx
_, err = tx.Exec(ctx, "UPDATE docs SET title = $1 WHERE id = $2", title, docID)
if err != nil {
    return err
}

// 2. Append TextCAS version atomically in the SAME pgx.Tx
expected := uint64(currentVersion)
res, err := pgxstore.WrapTx(tx).SaveVersion(ctx, scopeID, docID, body, pgstore.SaveOptions{
    ExpectedVersion: &expected,
    SkipIfUnchanged: true,
})
if err != nil {
    return err
}

return tx.Commit(ctx)
```

## Running Tests

```bash
# Pure core + unit tests (zero external services required)
cd adapters/go
go test -race ./...

# Full PostgreSQL 17 + Rust textcas-cli bidirectional interop tests
export TEXTCAS_TEST_PG="postgres://textcas_app@127.0.0.1:5432/textcas"
export TEXTCAS_TEST_ADMIN="postgres://postgres@127.0.0.1:5432/textcas"
export TEXTCAS_CLI_BIN="$(pwd)/../../target/debug/textcas"
go test -race -v ./...
```
