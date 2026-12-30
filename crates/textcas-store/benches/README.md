# Snapshot benchmark

Run from the repository root with Rust 1.75 and the committed lockfile.

~~~sh
cargo bench -p textcas-store --locked --features zstd --bench snapshots
~~~

[snapshots.csv](snapshots.csv) records one optimized run on Linux x86_64, Intel Xeon E5-2690 v3. Timings vary with machine load. All sizes are decimal bytes. Each size uses a fixed-seed (42) lowercase ASCII single paragraph. Version v replaces one character at (7919 × v) modulo document length. The 100 and 1000 checkpoints are cumulative. Both checkpoints verify the full document against the source.

- Chunk time includes primary paragraph scanning, FastCDC with a 32 KiB maximum, hashing and tree creation. Write time is excluded.
- Each adjacent Diff includes planning, progressive reads from the in-memory compressed store, decoding, verification and execution. Reads count distinct addresses per pair including tree nodes.
- Raw bytes sum distinct plaintext payloads, including nodes. Encoded bytes use the same addresses with zstd level 3 and plaintext fallback. Only first occurrences are submitted for storage. Both savings columns use 100 × (1 − stored bytes / (versions × text bytes)). Root manifests, indexes, database overhead and allocator costs are excluded.
- These figures describe sparse substitutions in synthetic text. Insertions, reformats, larger edits and real backend latency can change the results.
