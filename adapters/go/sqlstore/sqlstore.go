// Package sqlstore adapts Go's standard library database/sql (*sql.DB and *sql.Tx) to
// TextCAS pgstore with zero third-party dependencies.
package sqlstore

import (
	"context"
	"database/sql"
	"errors"

	"github.com/DonYum/TextCAS/adapters/go/pgstore"
)

type sqlExecutor interface {
	ExecContext(ctx context.Context, query string, args ...any) (sql.Result, error)
	QueryContext(ctx context.Context, query string, args ...any) (*sql.Rows, error)
	QueryRowContext(ctx context.Context, query string, args ...any) *sql.Row
}

type sqlRow struct {
	row *sql.Row
}

func (r sqlRow) Scan(dest ...any) error {
	err := r.row.Scan(dest...)
	if errors.Is(err, sql.ErrNoRows) {
		return pgstore.ErrNoRows
	}
	return err
}

type sqlRows struct {
	rows *sql.Rows
}

func (r sqlRows) Next() bool             { return r.rows.Next() }
func (r sqlRows) Scan(dest ...any) error { return r.rows.Scan(dest...) }
func (r sqlRows) Err() error             { return r.rows.Err() }
func (r sqlRows) Close()                 { _ = r.rows.Close() }

type dbtxAdapter struct {
	exec sqlExecutor
}

func (a dbtxAdapter) Exec(ctx context.Context, query string, args ...any) (int64, error) {
	res, err := a.exec.ExecContext(ctx, query, args...)
	if err != nil {
		return 0, err
	}
	n, err := res.RowsAffected()
	if err != nil {
		return 0, nil
	}
	return n, nil
}

func (a dbtxAdapter) Query(ctx context.Context, query string, args ...any) (pgstore.Rows, error) {
	rows, err := a.exec.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	return sqlRows{rows: rows}, nil
}

func (a dbtxAdapter) QueryRow(ctx context.Context, query string, args ...any) pgstore.Row {
	return sqlRow{row: a.exec.QueryRowContext(ctx, query, args...)}
}

type dbRunner struct {
	db *sql.DB
}

func (r dbRunner) RunInReadCommittedTx(ctx context.Context, fn func(tx pgstore.DBTX) error) error {
	tx, err := r.db.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelReadCommitted})
	if err != nil {
		return err
	}
	if err := fn(dbtxAdapter{exec: tx}); err != nil {
		_ = tx.Rollback()
		return err
	}
	return tx.Commit()
}

// WrapTx binds TextCAS operations directly to a caller-managed *sql.Tx so TextCAS writes commit
// or roll back atomically alongside business tables.
func WrapTx(tx *sql.Tx) *pgstore.TxStore {
	return pgstore.NewTxStore(dbtxAdapter{exec: tx})
}

// New creates a *pgstore.Store backed by a PostgreSQL *sql.DB pool.
func New(db *sql.DB) *pgstore.Store {
	return pgstore.NewStore(dbtxAdapter{exec: db}, dbRunner{db: db})
}
