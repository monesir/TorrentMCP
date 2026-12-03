# Native constant subtitle shift

The first migration batch after `22c523e` moves only the existing MCP
`subtitle_shift` operation to Rust. It preserves its arguments, success receipt,
job status lookup, exclusive output creation, supported UTF-8/UTF-16 encodings,
BOM, line endings, styles and dialogue. The explicit offset remains the agent's
decision. No synchronization evidence is inferred from this operation.

The previous uncommitted prototype did not compile. Review also corrected
unbounded source loading, reordered ASS timestamp fields, blank-field handling,
relative output paths, open record handles during Windows replacement and the
stored success receipt's operation field. Timestamp edits now reconstruct the
document in one pass, retaining all other text. File work runs outside Tokio's
async worker threads. Existing Python clients retain their compatibility path.

## Verified on ssh pc, 2026-11-25

- 199 Rust tests passed; the existing external-network test stayed ignored.
- 33 fixture outputs matched the old bundle byte for byte: SRT, VTT, ASS and
  SSA, UTF-8 with/without BOM, both UTF-16 byte orders, LF/CRLF, reordered ASS
  fields, and the original Arabic SRT extracted from the real anime episode.
- The same MCP connection could retrieve each new job's completed status.
- Negative resulting timestamps, invalid offset types/ranges and output
  collisions were rejected; original file hashes stayed unchanged.
- Shift and subsequent status succeeded with an explicitly missing Python.
- The portable P2P workflow passed, including five media tracks, identity
  rejection, a smaller selected file, timeouts, sidecar overwrite protection,
  the large CLI inspection, comparison counts 4/2/1/1 and service shutdown.

Seven alternating paired calls on the same real episode subtitle had median
**161.301 ms before / 9.407 ms after** (about 94.2% lower). This measures the
explicit constant-offset operation in a ready MCP, including status persistence.
It does not measure network, model thinking, FPS correction or audio alignment.

Reproduce with two existing bundles and a NEW output directory:

```powershell
python scripts/verify-native-subtitle-shift.py --before-bundle OLD --after-bundle NEW --output NEW_DIRECTORY --real-subtitle EXISTING_SUBTITLE
```

The checked bundle is isolated under
`D:/CodexRemoteBuilds/TorrentXRustMigration-a6d6c135/bundle-shift-review-final`.
The shared trx installation was not replaced. Raw audit/results are under this
worktree's `.cache/migration-review` and the remote `verification` directory.

This is one completed batch, not completion of the whole migration. Encoding
repair, dialogue signatures, conservative FPS fitting, storage, providers and
execution coordination remain. The new private timestamp editor is not yet a
full reusable dialogue parser for the parallel subtitle diagnostic feature.
