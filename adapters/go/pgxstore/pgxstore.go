// Package pgxstore adapts github.com/jackc/pgx/v5 (pgx.Tx, *pgx.Conn, and *pgxpool.Pool) to
// TextCAS pgstore so Go services can write TextCAS versions inside their own pgx.Tx transactions.
package pgxstore

import (
	"context"
	"errors"

	"github.com/DonYum/TextCAS/adapters/go/pgstore"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

type pgxQuerier interface {
	Exec(ctx context.Context, sql string, arguments ...any) (pgconn.CommandTag, error)
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
}

type pgxRow struct {
	row pgx.Row
}

func (r pgxRow) Scan(dest ...any) error {
	err := r.row.Scan(dest...)
	if errors.Is(err, pgx.ErrNoRows) {
		return pgstore.ErrNoRows
	}
	return err
}

type pgxRows struct {
	rows pgx.Rows
}

func (r pgxRows) Next() bool             { return r.rows.Next() }
func (r pgxRows) Scan(dest ...any) error { return r.rows.Scan(dest...) }
func (r pgxRows) Err() error             { return r.rows.Err() }
func (r pgxRows) Close()                 { r.rows.Close() }

type dbtxAdapter struct {
	q pgxQuerier
}

func (a dbtxAdapter) Exec(ctx context.Context, query string, args ...any) (int64, error) {
	tag, err := a.q.Exec(ctx, query, args...)
	if err != nil {
		return 0, err
	}
	return tag.RowsAffected(), nil
}

func (a dbtxAdapter) Query(ctx context.Context, query string, args ...any) (pgstore.Rows, error) {
	rows, err := a.q.Query(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	return pgxRows{rows: rows}, nil
}

func (a dbtxAdapter) QueryRow(ctx context.Context, query string, args ...any) pgstore.Row {
	return pgxRow{row: a.q.QueryRow(ctx, query, args...)}
}

type txBeginner interface {
	BeginTx(ctx context.Context, txOptions pgx.TxOptions) (pgx.Tx, error)
}

type pgxRunner struct {
	b txBeginner
}

func (r pgxRunner) RunInReadCommittedTx(ctx context.Context, fn func(tx pgstore.DBTX) error) error {
	tx, err := r.b.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.ReadCommitted})
	if err != nil {
		return err
	}
	if err := fn(dbtxAdapter{q: tx}); err != nil {
		_ = tx.Rollback(ctx)
		return err
	}
	return tx.Commit(ctx)
}

// WrapTx binds TextCAS operations directly to a caller-managed pgx.Tx so TextCAS chunks and
// manifests commit or roll back atomically with business table writes.
func WrapTx(tx pgx.Tx) *pgstore.TxStore {
	return pgstore.NewTxStore(dbtxAdapter{q: tx})
}

// New creates a *pgstore.Store backed by a *pgxpool.Pool.
func New(pool *pgxpool.Pool) *pgstore.Store {
	return pgstore.NewStore(dbtxAdapter{q: pool}, pgxRunner{b: pool})
}

// NewConn creates a *pgstore.Store backed by a single *pgx.Conn.
func NewConn(conn *pgx.Conn) *pgstore.Store {
	return pgstore.NewStore(dbtxAdapter{q: conn}, pgxRunner{b: conn})
}
