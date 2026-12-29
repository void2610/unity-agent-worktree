# Unity Agent Worktree

`uaw` is a Rust CLI for short-lived Unity worktrees. It creates ordinary Git worktrees, gives each its own copy-on-write `Library/` on macOS, and can reclaim released worktrees on the next checkout. It does not require Bash, Unity's worktree-cow tool, or an agent-specific plugin.

## Install

You need Rust 1.89+, Git 2.40+ and macOS with APFS for warm caches. The project and worktrees must use the same volume. This version supports a Unity project at the non-bare repository root.

```sh
cargo install --locked --git https://github.com/void2610/unity-agent-worktree
```

## Use

Open the main worktree in Unity once to import it, then close the Editor and leave the main checkout clean.

```sh
uaw seed --target mac
uaw acquire enemy-ai --target mac
uaw run enemy-ai -- codex
uaw release enemy-ai
uaw gc                          # preview; never removes anything
uaw gc --apply                  # apply the default 30-minute grace period
```

- `acquire` prints the absolute path on stdout. The path is under the sibling `<repo>.uaw-worktrees/` directory. The branch is `uaw/<name>`, based on the main checkout's HEAD by default. Use a unique name for each task; the branch is retained even after collection.
- Pass `--base <ref>` to choose another starting commit, `--init-submodules` to initialize its submodules, or `--cold` for a normal checkout without a warm cache. There is no implicit full-copy fallback.
- Each successful `acquire` runs the same guarded cleanup as `gc --apply`. Use `--no-gc` to opt out, or `--grace-minutes <n>` to set the grace period. A failed acquisition does not trigger cleanup.
- `run` holds a lease until the foreground command exits. Do not release the worktree while editors, detached subprocesses, or other sessions are using it. `release` is explicit; the tool never infers release from inactivity, PID age, or a crashed wrapper.
- An agent's setup and teardown can call `acquire` and `release`; teardown should only release after the worktree is no longer in use. Hooks are optional. Nothing is installed into an agent or a project by the CLI.

## Cache policy

Warm snapshots are opt-in. `seed` reads the imported cache only when the main worktree has no detected Unity process using its database files. It refuses untracked changes or ignored inputs under Assets, Packages and ProjectSettings. The seed is keyed by the Editor version file, package manifest and lock, OS/architecture, and the supplied target label. Use the label of the actual imported Editor target; it is not an assertion about the Editor's build setting. Re-seed after changing it. Dependencies reached via paths outside the project (for example local packages) should be managed independently.

The snapshot takes an allowlist of import caches: Asset Database, artifacts/DataStore, the package cache and manager state, and shader cache. It does not copy Bee, BurstCache, ScriptAssemblies, or Unity's Editor/session locks. Costly imports may be reused, but compilation, package resolution and imports for changed assets may still happen. The native macOS backend calls `clonefile(2)` per regular file, rejects symlinks and special files, and does not fall back to byte copying. It publishes a complete cache atomically without replacing an existing `Library/`.

## Cleanup policy

The tool checks only its own registered worktrees. A candidate must be released, past the configured grace period, on its original branch and commit, have no Git operation or session lease in flight, and have no detected live Unity Editor. Tracked changes, untracked files, and ignored files outside `Library/`, `Logs/`, `Temp/` and `obj/` block removal. Those four directories are treated as generated and discardable: do not keep work in them. Nested repositories, links, and nested volumes inside them also block cleanup. A named branch is never deleted.

Repositories with submodules are supported for checkout, but their worktrees are intentionally retained by automatic cleanup. Git may require force to remove a worktree containing submodules, which this CLI never uses. A crash, ambiguous editor/process check, or changed checkout should leave the worktree for manual review. The leases coordinate callers of this tool; they do not lock out independent apps or manual Git edits. Do not run automatic cleanup concurrently with manual use of a released worktree.

## Development

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Integration tests use disposable repositories. The macOS tests exercise native APFS clones with synthetic cache files and check that editor state, mismatched packages, and links fail safely. A disposable project was also opened before and after hydration with Unity 6000.3.10f1 on Apple Silicon; this is a smoke check, not a benchmark. On Linux, the Git/session checks can be run locally with cold checkouts; there is no warm-cache backend.
