# `textcas-wasm`

Pure synchronous WebAssembly / TypeScript bindings for `textcas-core` (zero `tokio`, zero OS I/O, zero network dependencies).

## Exposed Synchronous API

- `chunkText(text, config?)`
- `planDiff(oldManifest, newManifest)`
- `executeDiff(oldManifest, newManifest, plan, chunks, options?)`
- `planDiffAgainstText(manifest, draftText, config?)`
- `executeDiffAgainstText(manifest, draftText, plan, chunks, options?)`
- `reconstructText(manifest, chunks)`
- `verifyManifest(manifest, chunks)`
- `formatUnifiedDiff(result)`
- `requiredChunkHashes(manifest)`
- `hashText(text)`

## Build & Verify

```bash
cd crates/textcas-wasm
npm install
npm run verify
```

`npm run verify` runs:
1. `npm run build` — compiles `wasm32-unknown-unknown` with the `wasm-release` profile and emits `pkg/nodejs`, `pkg/web`, and `pkg/bundler` bindings + `.d.ts` declarations.
2. `npm run typecheck` — strict TypeScript check against generated `.d.ts`.
3. `npm run test` — runs Vitest against `spec/vectors/v1-golden-vectors.json` and `spec/vectors/v1-interop.json`.
4. `npm run check:bundle` — verifies `.wasm` size budget, zero WASI/OS imports, zero `tokio`/DB crates in `cargo tree`, and complete `.d.ts` exports.
