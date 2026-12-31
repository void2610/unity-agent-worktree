# Unity Agent Worktree

`uaw` is a Rust CLI for short-lived Unity worktrees. It creates ordinary Git worktrees, gives each its own copy-on-write `Library/` on macOS or Windows, and can reclaim released worktrees on the next checkout. It does not require Bash, Unity's worktree-cow tool, or an agent-specific plugin.

## Install

You need Rust 1.89+ and Git 2.40+. Warm caches require APFS on macOS or [ReFS block cloning](https://learn.microsoft.com/windows-server/storage/refs/block-cloning) on Windows (for example, a Windows 11 ReFS Dev Drive). The repository, snapshots and worktrees must be on the same volume. For NTFS, use `uaw acquire NAME --cold`; the tool never falls back to an ordinary full copy. This version supports a Unity project at the non-bare repository root.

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
- `run` holds a lease until the foreground command exits. It sets the working directory and `PWD` to the managed checkout, and clears inherited Git checkout, index and object paths so child processes use its Git state. Do not release the worktree while editors, detached subprocesses, or other sessions are using it. `release` is explicit; the tool never infers release from inactivity, PID age, or a crashed wrapper.
- An agent's setup and teardown can call `acquire` and `release`; teardown should only release after the worktree is no longer in use. Hooks are optional. Nothing is installed into an agent or a project by the CLI.

## Cache policy

Warm snapshots are opt-in. `seed` reads the imported cache only when the main worktree has no detected Unity process using its database files. It refuses untracked changes, ignored inputs and index flags that can hide edits (`skip-worktree` or `assume-unchanged`) under Assets, Packages and ProjectSettings, including initialized submodules within these input paths. Missing or mismatched input submodules, nested Git metadata and unchecked links fail closed. The seed is keyed by the Editor version file, package manifest and lock, OS/architecture, and the supplied target label. Use the label of the actual imported Editor target; it is not an assertion about the Editor's build setting. Re-seed after changing it. Dependencies reached via paths outside the project (for example local packages) should be managed independently.

The snapshot takes an allowlist of import caches: Asset Database, artifacts/DataStore, the package cache and manager state, and shader cache. It does not copy Bee, BurstCache, ScriptAssemblies, or Unity's Editor/session locks. Costly imports may be reused, but compilation, package resolution and imports for changed assets may still happen. The native macOS backend calls `clonefile(2)` per regular file. Windows uses `FSCTL_DUPLICATE_EXTENTS_TO_FILE` for complete ReFS allocation units and writes at most one partial allocation unit per file. If Windows rejects an aligned request (for example, an integrity-stream mismatch), the cache operation fails rather than falling back to a full copy. Both backends reject links and special files and publish a complete cache without replacing an existing `Library/`.

## Cleanup policy

The tool checks only its own registered worktrees. A candidate must be released, past the configured grace period, on its original branch and commit, have no Git operation or session lease in flight, and have no detected live Unity Editor. Tracked changes, untracked files, and ignored files outside `Library/`, `Logs/`, `Temp/` and `obj/` block removal. Those four directories are treated as generated and discardable: do not keep work in them. Nested repositories, links, and nested volumes inside them also block cleanup. A named branch is never deleted. If the private HEAD reflog is missing or contains a different commit, worktree-private refs exist, or nested Git metadata is found elsewhere in the worktree, collection retains the checkout. It also verifies that the registry can be written before deletion. A released entry whose checkout and Git registration were both removed independently can be forgotten without deleting its branch; preview reports this as `stale`.

Uninitialized gitlinks without private module metadata may be collected normally. For an initialized submodule, `acquire --init-submodules` records a fingerprint of the private Git metadata created during that acquisition (including refs, reflogs, object files, and configuration). GC requires an exact match for every initialized module, including nested ones, and independently checks Git status, detached HEAD, other registrations, private history, and editor state. The parent may contain only the usual discardable Unity directories; submodules must contain no changed, untracked or ignored files. A single `git worktree remove --force` is used only for this verified private-module case after a final recheck under the session lease. A Git lock is never overridden and no branch is deleted. Legacy or manually initialized modules without a recorded baseline, shared metadata, and any changed module metadata are retained for manual review.

During `acquire`, the provisional checkout starts detached. Warm-cache checks run before submodule initialization. The tool creates `uaw/<name>` only after checkout and cache setup succeed. If setup fails, including a nonzero post-checkout hook, rollback checks the original commit, private HEAD reflog, locks, index flags, private Git directories, and working files recursively. Missing reflogs or detached work later reset to the starting commit block removal. Even ignored files under `Library/` prevent rollback. Git requires a single `--force` to remove a new checkout with private submodule metadata, including an empty `modules/` left by a failed clone. Rollback may use that exception only for the failed acquisition that started initialization while holding its lease. A Git worktree lock still blocks removal.

A crash, ambiguous editor/process check, or changed checkout should leave the worktree for manual review. The leases coordinate callers of this tool; they do not lock out independent apps or manual Git edits. Do not run automatic cleanup concurrently with manual use of a released worktree.

## Development

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Integration tests use disposable repositories. The macOS tests exercise native APFS clones with synthetic cache files and check that editor state, mismatched packages, and links fail safely. A disposable project was also opened before and after hydration with Unity 6000.3.10f1 on Apple Silicon; this is a smoke check, not a benchmark. On Linux, run the Git/session checks locally with cold checkouts; there is no warm-cache backend. On Windows, the platform tests check session and database handles. To run the volume-specific tests in PowerShell, set each variable to an existing writable scratch directory on that filesystem:

```powershell
$env:UAW_TEST_NTFS_DIR = 'C:\scratch'
cargo test --locked windows_ntfs_fails_closed_for_warm_cache -- --ignored
$env:UAW_TEST_REFS_DIR = 'R:\scratch'
cargo test --locked windows_refs_clones_aligned_data_and_final_partial_unit -- --ignored
```
