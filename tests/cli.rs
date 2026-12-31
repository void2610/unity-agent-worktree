#![cfg(any(unix, windows))]

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    ok(&out);
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn ok(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

struct Fixture {
    _files: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::at(tempfile::tempdir().unwrap())
    }

    fn at(files: tempfile::TempDir) -> Self {
        #[cfg(windows)]
        let parent = dunce::canonicalize(files.path()).unwrap();
        #[cfg(not(windows))]
        let parent = files.path().canonicalize().unwrap();
        let repo = parent.join("project has spaces");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-qb", "main"]);
        git(&repo, &["config", "user.name", "Fixture"]);
        git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        fs::write(
            repo.join(".gitignore"),
            "/Library/\n/Logs/\n/Temp/\n/obj/\n*.local\n",
        )
        .unwrap();
        fs::write(repo.join("Tracked"), "base").unwrap();
        fs::create_dir(repo.join("ProjectSettings")).unwrap();
        fs::create_dir(repo.join("Packages")).unwrap();
        fs::write(
            repo.join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 6000.3.10f1\n",
        )
        .unwrap();
        fs::write(
            repo.join("Packages/manifest.json"),
            r#"{"dependencies":{}}"#,
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "fixture"]);
        Self {
            _files: files,
            repo,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_uaw"));
        command.arg("--repo").arg(&self.repo);
        command
    }

    fn uaw(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn cold(&self, name: &str) -> PathBuf {
        let out = self.uaw(&["acquire", name, "--cold", "--no-gc"]);
        ok(&out);
        PathBuf::from(stdout(&out).trim())
    }

    fn apply(&self) -> Output {
        self.uaw(&["gc", "--apply", "--grace-minutes", "0"])
    }
}

#[test]
fn preview_and_auto_gc_never_delete_the_branch() {
    let f = Fixture::new();
    let first = f.cold("one");
    fs::create_dir(first.join("Library")).unwrap();
    fs::write(first.join("Library/cache"), "discardable cache").unwrap();
    ok(&f.uaw(&["release", "one"]));
    let preview = f.uaw(&["gc", "--grace-minutes", "0"]);
    ok(&preview);
    assert!(stdout(&preview).contains("eligible\tone"));
    assert!(first.exists());
    let out = f.uaw(&["acquire", "two", "--cold", "--grace-minutes", "0"]);
    ok(&out);
    assert!(!first.exists());
    assert!(PathBuf::from(stdout(&out).trim()).exists());
    assert_eq!(
        git(&f.repo, &["rev-parse", "uaw/one"]),
        git(&f.repo, &["rev-parse", "main"])
    );
    assert!(!stdout(&f.uaw(&["list", "--json"])).contains("\"one\""));
}

#[test]
fn active_dirty_untracked_ignored_and_local_commits_survive() {
    let f = Fixture::new();
    let active = f.cold("active");
    let dirty = f.cold("dirty");
    let ignored = f.cold("ignored");
    let committed = f.cold("committed");
    let untracked = f.cold("untracked");
    for name in ["dirty", "ignored", "committed", "untracked"] {
        ok(&f.uaw(&["release", name]));
    }
    fs::write(dirty.join("Tracked"), "dirty").unwrap();
    fs::write(ignored.join("notes.local"), "important ignored content").unwrap();
    fs::write(untracked.join("scratch.txt"), "work").unwrap();
    git(
        &committed,
        &["commit", "--allow-empty", "-qm", "local commit"],
    );
    let out = f.apply();
    ok(&out);
    for path in [active, dirty, ignored, committed, untracked] {
        assert!(path.exists(), "{}", path.display());
    }
    let log = stderr(&out);
    for reason in [
        "not released",
        "tracked or untracked",
        "outside generated",
        "head changed",
    ] {
        assert!(log.contains(reason), "{log}");
    }
}

#[test]
fn git_lock_and_in_progress_git_operation_prevent_collection() {
    let f = Fixture::new();
    let locked = f.cold("locked");
    let rebase = f.cold("sequencer");
    ok(&f.uaw(&["release", "locked"]));
    ok(&f.uaw(&["release", "sequencer"]));
    git(&f.repo, &["worktree", "lock", locked.to_str().unwrap()]);
    let marker = git(
        &rebase,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "CHERRY_PICK_HEAD",
        ],
    );
    fs::write(marker, git(&f.repo, &["rev-parse", "HEAD"])).unwrap();
    let out = f.apply();
    ok(&out);
    assert!(locked.exists() && rebase.exists());
    assert!(stderr(&out).contains("Git worktree is locked"));
    assert!(stderr(&out).contains("CHERRY_PICK_HEAD"));
}

#[test]
fn managed_commands_hold_a_lease_and_preserve_exit_code() {
    let f = Fixture::new();
    let path = f.cold("lease");
    #[cfg(not(windows))]
    let mut child = f
        .command()
        .args([
            "run",
            "lease",
            "--",
            "sh",
            "-c",
            "touch ready; while [ ! -e stop ]; do sleep 0.05; done; exit 17",
        ])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    #[cfg(windows)]
    let mut child = f.command().args(["run", "lease", "--", "powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
        "New-Item -ItemType File ready | Out-Null; while (!(Test-Path -LiteralPath stop)) { Start-Sleep -Milliseconds 50 }; exit 17"])
        .stdout(Stdio::null()).spawn().unwrap();
    let started = Instant::now();
    while !path.join("ready").exists() && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ready = path.join("ready").exists();
    let release = f.uaw(&["release", "lease"]);
    fs::write(path.join("stop"), "").unwrap();
    let exit = child.wait().unwrap();
    assert!(ready);
    assert!(!release.status.success());
    assert!(stderr(&release).contains("session is still in use"));
    assert_eq!(exit.code(), Some(17));
    fs::remove_file(path.join("ready")).unwrap();
    fs::remove_file(path.join("stop")).unwrap();
    ok(&f.uaw(&["release", "lease"]));
    ok(&f.apply());
    assert!(!path.exists());
}

#[test]
fn nested_repo_and_unmanaged_checkout_are_not_removed() {
    let f = Fixture::new();
    let nested = f.cold("nested");
    ok(&f.uaw(&["release", "nested"]));
    fs::create_dir(nested.join("Library")).unwrap();
    git(&nested.join("Library"), &["init", "-q"]);
    let foreign = f._files.path().join("foreign");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-qb",
            "foreign",
            foreign.to_str().unwrap(),
            "main",
        ],
    );
    ok(&f.apply());
    assert!(nested.join("Library/.git").is_dir());
    assert!(foreign.exists());
    assert!(!f.uaw(&["acquire", "../escape", "--cold"]).status.success());
}

#[test]
fn submodule_worktrees_initialized_after_acquisition_are_retained() {
    let f = Fixture::new();
    let child = Fixture::new();
    git(
        &f.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            child.repo.to_str().unwrap(),
            "dependency",
        ],
    );
    git(&f.repo, &["commit", "-qam", "add dependency"]);
    let path = f.cold("submodule");
    git(
        &path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ],
    );
    ok(&f.uaw(&["release", "submodule"]));
    let out = f.apply();
    ok(&out);
    assert!(stderr(&out).contains("lacks an acquisition baseline"));
    assert!(path.join("dependency/Tracked").exists());
}

#[test]
fn assume_unchanged_edits_are_never_collected() {
    let f = Fixture::new();
    let path = f.cold("hidden");
    ok(&f.uaw(&["release", "hidden"]));
    git(&path, &["update-index", "--assume-unchanged", "Tracked"]);
    fs::write(path.join("Tracked"), "real local edit").unwrap();
    assert!(git(&path, &["status", "--porcelain"]).is_empty());
    let gc = f.apply();
    ok(&gc);
    assert!(stderr(&gc).contains("assume-unchanged"));
    assert_eq!(
        fs::read_to_string(path.join("Tracked")).unwrap(),
        "real local edit"
    );
}
#[test]
fn failed_acquire_does_not_trigger_gc() {
    let f = Fixture::new();
    let path = f.cold("released");
    ok(&f.uaw(&["release", "released"]));
    let out = f.uaw(&[
        "acquire",
        "new",
        "--cold",
        "--base",
        "does-not-exist",
        "--grace-minutes",
        "0",
    ]);
    assert!(!out.status.success());
    assert!(path.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_caches_are_private_and_mismatched_checkouts_are_rejected() {
    let f = Fixture::new();
    let library = f.repo.join("Library");
    fs::create_dir(&library).unwrap();
    fs::create_dir(library.join("Artifacts")).unwrap();
    fs::create_dir(library.join("Bee")).unwrap();
    fs::write(library.join("ArtifactDB"), "donor").unwrap();
    fs::write(library.join("Artifacts/hash"), "fixture").unwrap();
    fs::write(library.join("Artifacts/uds.lock"), "stale").unwrap();
    fs::write(library.join("Bee/compiler"), "absolute paths").unwrap();
    ok(&f.uaw(&["seed", "--target", "mac"]));
    let created = f.uaw(&["acquire", "warm", "--target", "mac", "--no-gc"]);
    ok(&created);
    let path = PathBuf::from(stdout(&created).trim());
    assert_eq!(
        fs::read_to_string(path.join("Library/Artifacts/hash")).unwrap(),
        "fixture"
    );
    assert!(!path.join("Library/Bee").exists());
    assert!(!path.join("Library/Artifacts/uds.lock").exists());
    fs::write(path.join("Library/ArtifactDB"), "separate").unwrap();
    assert_eq!(
        fs::read_to_string(library.join("ArtifactDB")).unwrap(),
        "donor"
    );
    fs::write(f.repo.join("Packages/manifest.json"), "{}").unwrap();
    git(&f.repo, &["commit", "-qam", "new packages"]);
    let wrong = f.uaw(&["acquire", "mismatch", "--target", "mac", "--no-gc"]);
    assert!(!wrong.status.success());
    assert!(
        stderr(&wrong).contains("package manifest/lock differs"),
        "{}",
        stderr(&wrong)
    );
    assert!(!path.parent().unwrap().join("mismatch").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn active_editor_marker_and_cache_symlinks_are_refused() {
    let f = Fixture::new();
    let library = f.repo.join("Library");
    fs::create_dir(&library).unwrap();
    fs::write(library.join("ArtifactDB"), "fixture").unwrap();
    let held = fs::File::open(library.join("ArtifactDB")).unwrap();
    let busy = f.uaw(&["seed"]);
    assert!(!busy.status.success());
    assert!(stderr(&busy).contains("appears open"), "{}", stderr(&busy));
    drop(held);
    std::os::unix::fs::symlink(f.repo.join("Tracked"), library.join("Artifacts")).unwrap();
    let unsafe_link = f.uaw(&["seed"]);
    assert!(!unsafe_link.status.success());
    assert!(
        stderr(&unsafe_link).contains("refusing symlink"),
        "{}",
        stderr(&unsafe_link)
    );
    assert_eq!(fs::read_to_string(f.repo.join("Tracked")).unwrap(), "base");
}

#[cfg(windows)]
#[test]
fn windows_running_unity_state_and_open_cache_are_kept() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let f = Fixture::new();
    let path = f.cold("windows-locks");
    let cache = path.join("Library");
    fs::create_dir(&cache).unwrap();
    let marker = cache.join("EditorInstance.json");
    fs::write(
        &marker,
        format!("{{\"process_id\":{}}}", std::process::id()),
    )
    .unwrap();
    let active = f.uaw(&["release", "windows-locks"]);
    assert!(!active.status.success());
    assert!(
        stderr(&active).contains("may still be live"),
        "{}",
        stderr(&active)
    );
    fs::remove_file(marker).unwrap();
    let db = cache.join("ArtifactDB");
    fs::write(&db, "fixture").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&db)
        .unwrap();
    let busy = f.uaw(&["release", "windows-locks"]);
    assert!(!busy.status.success());
    assert!(
        stderr(&busy).contains("open or inaccessible"),
        "{}",
        stderr(&busy)
    );
    drop(held);
    ok(&f.uaw(&["release", "windows-locks"]));
    ok(&f.apply());
    assert!(!path.exists());
}

#[cfg(windows)]
#[test]
#[ignore = "set UAW_TEST_NTFS_DIR to a writable NTFS directory"]
fn windows_ntfs_fails_closed_for_warm_cache() {
    let root = std::env::var_os("UAW_TEST_NTFS_DIR").expect("set UAW_TEST_NTFS_DIR");
    let f = Fixture::at(tempfile::tempdir_in(root).unwrap());
    fs::create_dir(f.repo.join("Library")).unwrap();
    fs::write(f.repo.join("Library/ArtifactDB"), "fixture").unwrap();
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("require ReFS"), "{}", stderr(&out));
    assert!(f.cold("ntfs").exists());
    assert!(!stdout(&f.uaw(&["list", "--json"])).contains("\"snapshot\": {"));
}

#[cfg(windows)]
#[test]
#[ignore = "set UAW_TEST_REFS_DIR to a writable ReFS directory"]
fn windows_refs_clones_aligned_data_and_final_partial_unit() {
    let root = std::env::var_os("UAW_TEST_REFS_DIR").expect("set UAW_TEST_REFS_DIR");
    let f = Fixture::at(tempfile::tempdir_in(root).unwrap());
    fs::create_dir(f.repo.join("Library")).unwrap();
    let original = f.repo.join("Library/ArtifactDB");
    let data: Vec<_> = (0..(2 * 1024 * 1024 + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    fs::write(&original, &data).unwrap();
    ok(&f.uaw(&["seed"]));
    let out = f.uaw(&["acquire", "refs", "--no-gc"]);
    ok(&out);
    let path = PathBuf::from(stdout(&out).trim()).join("Library/ArtifactDB");
    assert_eq!(fs::read(&path).unwrap(), data);
    use std::io::{Seek, SeekFrom, Write};
    let mut w = fs::OpenOptions::new().write(true).open(path).unwrap();
    w.seek(SeekFrom::Start(65536)).unwrap();
    w.write_all(b"private edit").unwrap();
    assert_eq!(fs::read(original).unwrap(), data);
}

#[test]
fn run_sets_pwd_for_programs_that_do_not_start_a_shell() {
    let f = Fixture::new();
    let tree = f.cold("pwd");
    let mut cmd = f.command();
    cmd.env("PWD", &f.repo).args(["run", "pwd", "--"]);
    #[cfg(unix)]
    cmd.args(["printenv", "PWD"]);
    #[cfg(windows)]
    cmd.args([
        "powershell.exe",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$env:PWD",
    ]);
    let out = cmd.output().unwrap();
    ok(&out);
    assert_eq!(Path::new(stdout(&out).trim()), tree);
}

#[test]
fn run_ignores_the_callers_checkout_and_index() {
    let f = Fixture::new();
    let tree = f.cold("patch");
    let git_dir = f.repo.join(".git");
    let in_tree = |args: &[&str]| {
        let out = f
            .command()
            .env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", &f.repo)
            .env("GIT_COMMON_DIR", &git_dir)
            .env("GIT_INDEX_FILE", git_dir.join("index"))
            .args(["run", "patch", "--", "git"])
            .args(args)
            .output()
            .unwrap();
        ok(&out);
        stdout(&out).trim().to_owned()
    };
    assert_eq!(in_tree(&["branch", "--show-current"]), "uaw/patch");
    fs::write(tree.join("Tracked"), "worktree change").unwrap();
    in_tree(&["add", "--", "Tracked"]);
    assert_eq!(git(&tree, &["show", ":Tracked"]), "worktree change");
    assert_eq!(git(&f.repo, &["show", ":Tracked"]), "base");
}

#[cfg(target_os = "macos")]
#[test]
fn seed_rejects_hidden_project_edits() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::new();
        let library = f.repo.join("Library");
        fs::create_dir(&library).unwrap();
        fs::write(library.join("ArtifactDB"), "fixture").unwrap();
        // A local Git setting on an unrelated file is not a Unity import input.
        git(&f.repo, &["update-index", flag, "Tracked"]);
        ok(&f.uaw(&["seed"]));
        let file = "ProjectSettings/ProjectVersion.txt";
        git(&f.repo, &["update-index", flag, file]);
        fs::write(f.repo.join(file), "m_EditorVersion: 6000.3.9f1\n").unwrap();
        assert_eq!(git(&f.repo, &["status", "--porcelain"]), "");
        let attempt = f.uaw(&["seed"]);
        assert!(
            !attempt.status.success(),
            "accepted an uncommitted Editor version"
        );
        assert!(
            stderr(&attempt).contains(&flag[2..]),
            "{}",
            stderr(&attempt)
        );
    }
}

fn add_dependency(f: &Fixture, child: &Fixture) {
    git(
        &f.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            child.repo.to_str().unwrap(),
            "vendor/child module",
        ],
    );
    git(&f.repo, &["commit", "-qam", "add dependency"]);
}

fn checkout(f: &Fixture, name: &str) -> PathBuf {
    f.repo
        .parent()
        .unwrap()
        .join("project has spaces.uaw-worktrees")
        .join(name)
}

fn assert_no_checkout(f: &Fixture, name: &str) {
    let path = checkout(f, name);
    assert!(!path.exists(), "left checkout at {}", path.display());
    let registered = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert_eq!(registered.matches("worktree ").count(), 1, "{registered}");
    assert!(
        git(&f.repo, &["branch", "--list", &format!("uaw/{name}")]).is_empty(),
        "acquire created a branch before setup completed"
    );
}

// A deliberately incompatible seed works even on a cold-only volume.
fn mismatched_seed(f: &Fixture) {
    let meta = f.repo.join(".git/unity-agent-worktree");
    fs::create_dir_all(meta.join("snapshot-test")).unwrap();
    let state = serde_json::json!({
        "version": 1,
        "snapshot": {"directory":"snapshot-test", "fingerprint":"mismatch", "target":"mac"},
        "entries": {}
    });
    fs::write(meta.join("state.json"), state.to_string()).unwrap();
}

#[test]
fn mismatched_seed_skips_submodule_setup_and_allows_retry() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    mismatched_seed(&f);
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "none")
        .args([
            "acquire",
            "retry",
            "--target",
            "mac",
            "--init-submodules",
            "--no-gc",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("package manifest/lock differs"),
        "{}",
        stderr(&out)
    );
    assert_no_checkout(&f, "retry");
    let retry = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["acquire", "retry", "--cold", "--init-submodules", "--no-gc"])
        .output()
        .unwrap();
    ok(&retry);
    let path = checkout(&f, "retry");
    assert_eq!(git(&path, &["branch", "--show-current"]), "uaw/retry");
    assert!(path.join("vendor/child module/Tracked").is_file());
}

// Fail a local-only submodule update *after* checkout, without racing the
// process or depending on a platform's cache backend. Git supplies the SHA.
fn interrupted_update(f: &Fixture, name: &str, change: &str) -> Output {
    let script = format!(
        "!set -e; git checkout -q --detach \"$1\"; {change}; echo fixture-interruption >&2; exit 42; :"
    );
    git(
        &f.repo,
        &["config", "submodule.vendor/child module.update", &script],
    );
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["acquire", name, "--cold", "--init-submodules", "--no-gc"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).lines().any(|s| s == "fixture-interruption"),
        "{}",
        stderr(&out)
    );
    out
}

#[test]
fn failed_setup_removes_only_the_pristine_new_submodule_checkout() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    let url = git(&f.repo, &["config", "submodule.vendor/child module.url"]);
    let out = interrupted_update(&f, "clean", ":");
    assert_no_checkout(&f, "clean");
    assert!(
        !stderr(&out).contains("could not roll back"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("vendor/child module/Tracked")).unwrap(),
        "base"
    );
    assert_eq!(
        git(&f.repo, &["config", "submodule.vendor/child module.url"]),
        url
    );
}

#[test]
fn failed_setup_keeps_hidden_edits_and_locks_in_the_parent_or_child() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    for (name, change) in [
        (
            "ignored",
            "mkdir ../../Library; echo mine > ../../Library/cache",
        ),
        ("nestedgit", "git init -q Packages"),
        ("hidden", "echo mine > .private.local"),
        ("extra", "echo mine > .secret"),
        ("changed", "echo mine > Tracked"),
        (
            "flag",
            "git update-index --assume-unchanged Tracked; echo mine > Tracked",
        ),
        (
            "childlock",
            "touch \"$(git rev-parse --git-path index.lock)\"",
        ),
        (
            "skip",
            "git -C ../.. update-index --skip-worktree Tracked; echo mine > ../../Tracked",
        ),
        ("treelock", "git -C ../.. worktree lock ."),
        (
            "metafile",
            r#"echo mine > "$(git -C ../.. rev-parse --absolute-git-dir)/modules/mine.local""#,
        ),
        ("childhead", "git switch -qc private"),
        (
            "stash",
            "echo saved > Tracked; git -c user.name=Fixture -c user.email=test@example.invalid stash -q",
        ),
        ("parenthead", "git -C ../.. commit -qm local --allow-empty"),
        (
            "newhead",
            "git -c user.name=Test -c user.email=test@example.invalid -c commit.gpgsign=false commit -qm local --allow-empty",
        ),
    ] {
        let out = interrupted_update(&f, name, change);
        let path = checkout(&f, name);
        assert!(
            path.join("vendor/child module/Tracked").exists(),
            "lost {name}: {}",
            stderr(&out)
        );
        let saved = match name {
            "ignored" => Some(path.join("Library/cache")),
            "skip" => Some(path.join("Tracked")),
            "changed" | "flag" => Some(path.join("vendor/child module/Tracked")),
            "hidden" => Some(path.join("vendor/child module/.private.local")),
            "extra" => Some(path.join("vendor/child module/.secret")),
            _ => None,
        };
        if let Some(file) = saved {
            assert_eq!(fs::read_to_string(file).unwrap().trim(), "mine");
        }
        assert!(
            stderr(&out).contains("could not roll back"),
            "{name}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn recursive_setup_checks_grandchildren_and_preserves_ignored_files() {
    let grandchild = Fixture::new();
    let child = Fixture::new();
    let f = Fixture::new();
    add_dependency(&child, &grandchild);
    add_dependency(&f, &child);
    let init = "git submodule update --init --recursive";
    interrupted_update(&f, "nestedclean", init);
    assert_no_checkout(&f, "nestedclean");
    interrupted_update(
        &f,
        "nesteddirty",
        &format!("{init}; echo mine > 'vendor/child module/.private.local'"),
    );
    let saved =
        checkout(&f, "nesteddirty").join("vendor/child module/vendor/child module/.private.local");
    assert_eq!(fs::read_to_string(saved).unwrap().trim(), "mine");
}

#[test]
fn acquisition_never_reuses_an_existing_branch() {
    let f = Fixture::new();
    git(&f.repo, &["branch", "uaw/existing"]);
    let before = git(&f.repo, &["rev-parse", "uaw/existing"]);
    git(&f.repo, &["commit", "-qm", "later", "--allow-empty"]);
    let out = f.uaw(&["acquire", "existing", "--cold", "--no-gc"]);
    assert!(!out.status.success());
    assert!(!checkout(&f, "existing").exists());
    assert_eq!(git(&f.repo, &["rev-parse", "uaw/existing"]), before);
}

#[test]
fn aborted_clone_leaves_no_empty_modules_directory_or_branch() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "none")
        .args([
            "acquire",
            "denied",
            "--cold",
            "--init-submodules",
            "--no-gc",
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "the fixture must reject local clones"
    );
    assert_no_checkout(&f, "denied");
}

#[cfg(target_os = "macos")]
#[test]
fn hydration_failure_after_a_successful_submodule_update_is_rolled_back() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    fs::create_dir(f.repo.join("Library")).unwrap();
    fs::write(f.repo.join("Library/ArtifactDB"), "donor").unwrap();
    ok(&f.uaw(&["seed"]));
    let meta = f.repo.join(".git/unity-agent-worktree");
    let state = fs::read(meta.join("state.json")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&state).unwrap();
    let dir = meta.join(snapshot["snapshot"]["directory"].as_str().unwrap());
    std::os::unix::fs::symlink(f.repo.join("Tracked"), dir.join("Artifacts")).unwrap();
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["acquire", "badcache", "--init-submodules", "--no-gc"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("refusing symlink"),
        "{}",
        stderr(&out)
    );
    assert_no_checkout(&f, "badcache");
    assert_eq!(fs::read(meta.join("state.json")).unwrap(), state);
    assert_eq!(fs::read_to_string(f.repo.join("Tracked")).unwrap(), "base");
}

#[cfg(unix)]
fn track_link(f: &Fixture, name: &str, target: &Path) {
    git(&f.repo, &["config", "core.symlinks", "true"]);
    std::os::unix::fs::symlink(target, f.repo.join(name)).unwrap();
    git(&f.repo, &["add", "--", name]);
    git(&f.repo, &["commit", "-qm", "track symlink"]);
    assert!(git(&f.repo, &["ls-files", "--stage", "--", name]).starts_with("120000 "));
}

#[cfg(unix)]
#[test]
fn seed_mismatch_rolls_back_dangling_tracked_links_to_an_uninitialized_module() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    fs::create_dir(f.repo.join(".github")).unwrap();
    track_link(
        &f,
        ".editorconfig",
        Path::new("vendor/child module/Tracked"),
    );
    track_link(
        &f,
        ".github/CODEOWNERS",
        Path::new("../vendor/child module/Tracked"),
    );
    mismatched_seed(&f);
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "none")
        .args([
            "acquire",
            "dangling",
            "--target",
            "mac",
            "--init-submodules",
            "--no-gc",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("package manifest/lock differs"),
        "{}",
        stderr(&out)
    );
    assert!(
        !stderr(&out).contains("could not roll back"),
        "{}",
        stderr(&out)
    );
    assert_no_checkout(&f, "dangling");
    assert_eq!(
        fs::read_to_string(f.repo.join(".editorconfig")).unwrap(),
        "base"
    );
}

#[cfg(unix)]
#[test]
fn rollback_checks_tracked_module_symlinks_as_leaves_without_following_them() {
    let f = Fixture::new();
    let child = Fixture::new();
    let outside = Fixture::new();
    track_link(&child, "outside", &outside.repo);
    track_link(&child, "dangling", Path::new("no such file\n"));
    add_dependency(&f, &child);
    let out = interrupted_update(&f, "links", ":");
    assert!(
        !stderr(&out).contains("could not roll back"),
        "{}",
        stderr(&out)
    );
    assert_no_checkout(&f, "links");
    assert_eq!(
        fs::read_to_string(outside.repo.join("Tracked")).unwrap(),
        "base"
    );
    assert!(outside.repo.join(".git/HEAD").is_file());
}

#[cfg(unix)]
#[test]
fn rollback_preserves_new_modified_ignored_and_hidden_symlinks() {
    let f = Fixture::new();
    let child = Fixture::new();
    track_link(&child, "link", Path::new("Tracked"));
    add_dependency(&f, &child);
    for (name, change, leaf) in [
        ("newlink", "ln -s mine new", "new"),
        ("ignoredlink", "ln -s mine .ignored.local", ".ignored.local"),
        ("editedlink", "ln -sfn mine link", "link"),
        ("stagedlink", "ln -sfn mine link; git add link", "link"),
        (
            "hiddenlink",
            "git update-index --assume-unchanged link; ln -sfn mine link",
            "link",
        ),
        (
            "skippedlink",
            "git update-index --skip-worktree link; ln -sfn mine link",
            "link",
        ),
        ("typelink", "rm Tracked; ln -s mine Tracked", "Tracked"),
    ] {
        let out = interrupted_update(&f, name, change);
        assert!(
            stderr(&out).contains("could not roll back"),
            "{name}: {}",
            stderr(&out)
        );
        let saved = checkout(&f, name).join("vendor/child module").join(leaf);
        assert_eq!(fs::read_link(saved).unwrap(), Path::new("mine"));
    }
}

#[cfg(unix)]
#[test]
fn collection_still_rejects_symlinks_under_generated_directories() {
    let f = Fixture::new();
    let path = f.cold("generatedlink");
    fs::create_dir(path.join("Library")).unwrap();
    let link = path.join("Library/unsafe");
    std::os::unix::fs::symlink("../Tracked", &link).unwrap();
    ok(&f.uaw(&["release", "generatedlink"]));
    let out = f.apply();
    ok(&out);
    assert!(
        stderr(&out).contains("link or reparse point"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_link(link).unwrap(), Path::new("../Tracked"));
}

#[cfg(unix)]
fn post_checkout_hook(f: &Fixture, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hooks = f.repo.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, format!("#!/bin/sh\nset -e\n{script}\n")).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &f.repo,
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
}

#[cfg(unix)]
#[test]
fn failed_post_checkout_hook_rolls_back_a_pristine_checkout_and_allows_retry() {
    let f = Fixture::new();
    post_checkout_hook(&f, "exit 42");
    let out = f.uaw(&["acquire", "hook", "--cold", "--no-gc"]);
    assert!(!out.status.success());
    assert_no_checkout(&f, "hook");
    git(&f.repo, &["config", "core.hooksPath", "/dev/null"]);
    assert!(f.cold("hook").is_dir());
}

#[cfg(unix)]
#[test]
fn failed_post_checkout_hook_preserves_changed_files() {
    let f = Fixture::new();
    post_checkout_hook(&f, "echo mine > Tracked; exit 42");
    let out = f.uaw(&["acquire", "hookdirty", "--cold", "--no-gc"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("retained for manual review"));
    assert_eq!(
        fs::read_to_string(checkout(&f, "hookdirty").join("Tracked"))
            .unwrap()
            .trim(),
        "mine"
    );
}

#[cfg(unix)]
#[test]
fn rollback_preserves_detached_parent_commits_after_reset() {
    let f = Fixture::new();
    mismatched_seed(&f);
    post_checkout_hook(
        &f,
        "echo mine > draft.txt; git add draft.txt; git commit -qm private-work; git reset -q --hard \"$2\"",
    );
    let out = f.uaw(&["acquire", "reflog", "--target", "mac", "--no-gc"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("HEAD reflog"), "{}", stderr(&out));
    let path = checkout(&f, "reflog");
    let private_commit = git(&path, &["rev-parse", "HEAD@{1}"]);
    assert_eq!(
        git(&path, &["show", &format!("{private_commit}:draft.txt")]),
        "mine"
    );
    assert_eq!(
        git(&path, &["rev-parse", "HEAD"]),
        git(&f.repo, &["rev-parse", "main"])
    );
}

#[cfg(unix)]
#[test]
fn rollback_preserves_checkout_when_parent_reflog_cannot_be_verified() {
    let f = Fixture::new();
    post_checkout_hook(
        &f,
        "rm -f \"$(git rev-parse --git-path logs/HEAD)\"; exit 42",
    );
    let out = f.uaw(&["acquire", "missinglog", "--cold", "--no-gc"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("HEAD reflog"), "{}", stderr(&out));
    assert!(checkout(&f, "missinglog").is_dir());
}

#[test]
fn gc_retains_detached_history_after_return_to_managed_branch() {
    let f = Fixture::new();
    let path = f.cold("detached-history");
    git(&path, &["switch", "--detach", "-q"]);
    fs::write(path.join("draft.txt"), "private work").unwrap();
    git(&path, &["add", "draft.txt"]);
    git(&path, &["commit", "-qm", "detached"]);
    let private = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["switch", "-q", "uaw/detached-history"]);
    ok(&f.uaw(&["release", "detached-history"]));
    let out = f.apply();
    ok(&out);
    assert!(stderr(&out).contains("HEAD reflog"));
    assert!(path.is_dir());
    assert_eq!(
        git(&path, &["show", &format!("{private}:draft.txt")]),
        "private work"
    );
}

#[test]
fn gc_retains_nested_git_metadata_hidden_in_a_tracked_directory() {
    let f = Fixture::new();
    let path = f.cold("nested-metadata");
    git(&path.join("Packages"), &["init", "-q"]);
    let saved = path.join("Packages/.git/private-note");
    fs::write(&saved, "private work").unwrap();
    assert!(
        git(
            &path,
            &[
                "status",
                "--porcelain=v1",
                "--ignored=matching",
                "--untracked-files=all"
            ]
        )
        .is_empty()
    );
    ok(&f.uaw(&["release", "nested-metadata"]));
    let out = f.apply();
    ok(&out);
    assert!(
        stderr(&out).contains("unexpected nested repository"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_to_string(saved).unwrap(), "private work");
}

#[cfg(unix)]
#[test]
fn gc_allows_unchanged_tracked_symlink_without_following_it() {
    let f = Fixture::new();
    let outside = Fixture::new();
    track_link(&f, "source-link", &outside.repo);
    let path = f.cold("tracked-link");
    ok(&f.uaw(&["release", "tracked-link"]));
    ok(&f.apply());
    assert!(!path.exists());
    assert_eq!(
        fs::read_to_string(outside.repo.join("Tracked")).unwrap(),
        "base"
    );
}

#[cfg(target_os = "macos")]
fn add_import_module(parent: &Fixture, child: &Fixture) -> PathBuf {
    git(
        &parent.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            child.repo.to_str().unwrap(),
            "Assets/sub",
        ],
    );
    git(&parent.repo, &["commit", "-qam", "add import dependency"]);
    parent.repo.join("Assets/sub")
}

#[cfg(target_os = "macos")]
fn prepare_seed(f: &Fixture) -> Vec<u8> {
    fs::create_dir(f.repo.join("Library")).unwrap();
    fs::write(f.repo.join("Library/ArtifactDB"), "fixture").unwrap();
    ok(&f.uaw(&["seed"]));
    fs::read(f.repo.join(".git/unity-agent-worktree/state.json")).unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn seed_rejects_ignored_and_hidden_submodule_inputs_without_replacing_snapshot() {
    let f = Fixture::new();
    let child = Fixture::new();
    let path = add_import_module(&f, &child);
    let state = prepare_seed(&f);
    let ignored = path.join("notes.local");
    fs::write(&ignored, "ignored import input").unwrap();
    assert!(
        git(
            &f.repo,
            &["status", "--porcelain", "--ignore-submodules=none"]
        )
        .is_empty()
    );
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("Unity input submodule contains"),
        "{}",
        stderr(&out)
    );
    fs::remove_file(ignored).unwrap();
    git(&path, &["update-index", "--assume-unchanged", "Tracked"]);
    fs::write(path.join("Tracked"), "hidden input").unwrap();
    assert!(
        git(
            &f.repo,
            &["status", "--porcelain", "--ignore-submodules=none"]
        )
        .is_empty()
    );
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("assume-unchanged"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        fs::read(f.repo.join(".git/unity-agent-worktree/state.json")).unwrap(),
        state
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seed_rejects_ignored_grandchild_and_uninitialized_import_module() {
    let f = Fixture::new();
    let child = Fixture::new();
    let grandchild = Fixture::new();
    add_dependency(&child, &grandchild);
    let path = add_import_module(&f, &child);
    git(
        &f.repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    let state = prepare_seed(&f);
    let ignored = path.join("vendor/child module/hidden.local");
    fs::write(&ignored, "ignored nested input").unwrap();
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("Unity input submodule contains"),
        "{}",
        stderr(&out)
    );
    fs::remove_file(ignored).unwrap();
    git(&f.repo, &["submodule", "deinit", "--", "Assets/sub"]);
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not initialized"), "{}", stderr(&out));
    assert_eq!(
        fs::read(f.repo.join(".git/unity-agent-worktree/state.json")).unwrap(),
        state
    );
}

#[cfg(target_os = "macos")]
#[test]
fn seed_rejects_nested_repository_hidden_in_unity_inputs() {
    let f = Fixture::new();
    let state = prepare_seed(&f);
    git(&f.repo.join("Packages"), &["init", "-q"]);
    let out = f.uaw(&["seed"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("unexpected nested repository"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        fs::read(f.repo.join(".git/unity-agent-worktree/state.json")).unwrap(),
        state
    );
}

#[test]
fn gc_reconciles_only_released_missing_worktrees_with_no_registration() {
    let f = Fixture::new();
    let released = f.cold("removed-outside");
    let active = f.cold("removed-active");
    ok(&f.uaw(&["release", "removed-outside"]));
    for path in [&released, &active] {
        git(
            &f.repo,
            &["worktree", "remove", "--", path.to_str().unwrap()],
        );
    }
    let preview = f.uaw(&["gc", "--grace-minutes", "0"]);
    ok(&preview);
    assert!(stdout(&preview).contains("stale\tremoved-outside"));
    let before = f.uaw(&["list", "--json"]);
    assert!(stdout(&before).contains("\"removed-outside\""));
    ok(&f.apply());
    let after = f.uaw(&["list", "--json"]);
    assert!(!stdout(&after).contains("\"removed-outside\""));
    assert!(stdout(&after).contains("\"removed-active\""));
    assert_eq!(
        git(&f.repo, &["rev-parse", "uaw/removed-outside"]),
        git(&f.repo, &["rev-parse", "main"])
    );
}

#[test]
fn gc_never_forgets_missing_path_that_is_still_registered() {
    let f = Fixture::new();
    let path = f.cold("missing-registered");
    ok(&f.uaw(&["release", "missing-registered"]));
    fs::rename(&path, path.with_file_name("moved-manually")).unwrap();
    let out = f.apply();
    ok(&out);
    assert!(stderr(&out).contains("still has a Git registration"));
    assert!(stdout(&f.uaw(&["list", "--json"])).contains("\"missing-registered\""));
    assert!(path.with_file_name("moved-manually").is_dir());
}

#[cfg(unix)]
#[test]
fn gc_refuses_to_delete_if_registry_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    // Root bypasses filesystem permissions; the normal-user case exercises the actual failure.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new();
    let path = f.cold("registry-readonly");
    ok(&f.uaw(&["release", "registry-readonly"]));
    let registry = f.repo.join(".git/unity-agent-worktree");
    let mode = fs::metadata(&registry).unwrap().permissions().mode();
    fs::set_permissions(&registry, fs::Permissions::from_mode(mode & !0o222)).unwrap();
    let out = f.apply();
    fs::set_permissions(&registry, fs::Permissions::from_mode(mode)).unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("refusing checkout removal"),
        "{}",
        stderr(&out)
    );
    assert!(path.is_dir());
    ok(&f.apply());
    assert!(!path.exists());
}

#[test]
fn gc_retains_worktree_private_refs_not_reachable_from_branches() {
    let f = Fixture::new();
    let path = f.cold("private-ref");
    let private = git(
        &path,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "private work",
        ],
    );
    git(&path, &["update-ref", "refs/worktree/private", &private]);
    ok(&f.uaw(&["release", "private-ref"]));
    let out = f.apply();
    ok(&out);
    assert!(
        stderr(&out).contains("worktree-private refs"),
        "{}",
        stderr(&out)
    );
    assert_eq!(git(&path, &["rev-parse", "refs/worktree/private"]), private);
}

#[cfg(unix)]
#[test]
fn failed_acquire_preserves_worktree_private_refs() {
    let f = Fixture::new();
    post_checkout_hook(
        &f,
        "sha=$(git commit-tree 'HEAD^{tree}' -p HEAD -m private); git update-ref refs/worktree/private \"$sha\"; exit 42",
    );
    let out = f.uaw(&["acquire", "private-ref", "--cold", "--no-gc"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("worktree-private refs"),
        "{}",
        stderr(&out)
    );
    assert!(
        !git(
            &checkout(&f, "private-ref"),
            &["rev-parse", "refs/worktree/private"]
        )
        .is_empty()
    );
}

fn initialized_checkout(f: &Fixture, name: &str) -> PathBuf {
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["acquire", name, "--cold", "--init-submodules", "--no-gc"])
        .output()
        .unwrap();
    ok(&out);
    assert!(
        !stderr(&out).contains("automatic cleanup unavailable"),
        "{}",
        stderr(&out)
    );
    PathBuf::from(stdout(&out).trim())
}

#[test]
fn gc_collects_released_pristine_nested_submodules_on_next_acquire() {
    let f = Fixture::new();
    let child = Fixture::new();
    let grandchild = Fixture::new();
    add_dependency(&child, &grandchild);
    git(&child.repo, &["tag", "upstream-release"]);
    add_dependency(&f, &child);
    let path = initialized_checkout(&f, "with-submodules");
    let child_path = path.join("vendor/child module");
    assert!(child_path.join("vendor/child module/Tracked").is_file());
    let admin = PathBuf::from(git(&child_path, &["rev-parse", "--absolute-git-dir"]));
    fs::create_dir(path.join("Library")).unwrap();
    fs::write(path.join("Library/cache"), "discardable Unity cache").unwrap();
    ok(&f.uaw(&["release", "with-submodules"]));
    let before = f.uaw(&["gc", "--grace-minutes", "0"]);
    ok(&before);
    assert!(
        stdout(&before).contains("eligible\twith-submodules"),
        "{}",
        stdout(&before)
    );
    let out = f
        .command()
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args([
            "acquire",
            "next",
            "--cold",
            "--init-submodules",
            "--grace-minutes",
            "0",
        ])
        .output()
        .unwrap();
    ok(&out);
    assert!(!path.exists(), "{}", stderr(&out));
    assert!(!admin.exists());
    assert!(
        PathBuf::from(stdout(&out).trim())
            .join("vendor/child module/Tracked")
            .exists()
    );
    assert_eq!(
        git(&f.repo, &["rev-parse", "uaw/with-submodules"]),
        git(&f.repo, &["rev-parse", "main"])
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("vendor/child module/Tracked")).unwrap(),
        "base"
    );
}

#[test]
fn gc_collects_uninitialized_gitlinks_without_private_metadata() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    let path = f.cold("uninitialized");
    assert!(
        fs::read_dir(path.join("vendor/child module"))
            .unwrap()
            .next()
            .is_none()
    );
    ok(&f.uaw(&["release", "uninitialized"]));
    let out = f.apply();
    ok(&out);
    assert!(!path.exists(), "{}", stderr(&out));
}

#[test]
fn gc_keeps_submodule_metadata_and_dirty_files_even_when_parent_is_clean() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    for name in [
        "ignored",
        "tag",
        "localbranch",
        "config",
        "privatefile",
        "hidden",
        "detached",
        "object",
    ] {
        let path = initialized_checkout(&f, name);
        let module = path.join("vendor/child module");
        let admin = PathBuf::from(git(&module, &["rev-parse", "--absolute-git-dir"]));
        match name {
            "ignored" => fs::write(module.join("notes.local"), "private data").unwrap(),
            "tag" => {
                git(&module, &["tag", "private-tag"]);
            }
            "localbranch" => {
                git(&module, &["branch", "private-branch"]);
            }
            "config" => {
                git(&module, &["config", "user.name", "Private Name"]);
            }
            "privatefile" => fs::write(admin.join("private-note"), "keep me").unwrap(),
            "hidden" => {
                git(&module, &["update-index", "--assume-unchanged", "Tracked"]);
                fs::write(module.join("Tracked"), "private edit").unwrap();
            }
            "detached" => {
                let head = git(&module, &["rev-parse", "HEAD"]);
                git(
                    &module,
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--allow-empty",
                        "-qm",
                        "private",
                    ],
                );
                git(&module, &["reset", "--hard", &head]);
            }
            "object" => {
                git(
                    &module,
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit-tree",
                        "HEAD^{tree}",
                        "-p",
                        "HEAD",
                        "-m",
                        "unreferenced private object",
                    ],
                );
            }
            _ => unreachable!(),
        }
        ok(&f.uaw(&["release", name]));
        let out = f.apply();
        ok(&out);
        assert!(module.is_dir(), "lost {name}: {}", stderr(&out));
        assert!(admin.is_dir(), "lost metadata for {name}");
    }
}

#[test]
fn gc_retains_nested_module_with_changed_private_ref() {
    let f = Fixture::new();
    let child = Fixture::new();
    let grandchild = Fixture::new();
    add_dependency(&child, &grandchild);
    add_dependency(&f, &child);
    let path = initialized_checkout(&f, "nested-private");
    let nested = path.join("vendor/child module/vendor/child module");
    git(&nested, &["tag", "private-grandchild-tag"]);
    ok(&f.uaw(&["release", "nested-private"]));
    ok(&f.apply());
    assert!(nested.is_dir());
    assert!(!git(&nested, &["tag", "--list", "private-grandchild-tag"]).is_empty());
}

#[test]
fn gc_retains_submodules_after_baseline_is_removed_from_legacy_state() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    let path = initialized_checkout(&f, "legacy");
    ok(&f.uaw(&["release", "legacy"]));
    let state_path = f.repo.join(".git/unity-agent-worktree/state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["entries"]["legacy"]
        .as_object_mut()
        .unwrap()
        .remove("modules");
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    let out = f.apply();
    ok(&out);
    assert!(
        stderr(&out).contains("lacks an acquisition baseline"),
        "{}",
        stderr(&out)
    );
    assert!(path.join("vendor/child module/Tracked").exists());
}

#[test]
fn forced_gc_retains_unexpected_parent_worktree_metadata() {
    let f = Fixture::new();
    let child = Fixture::new();
    add_dependency(&f, &child);
    let path = initialized_checkout(&f, "parent-metadata");
    let admin = PathBuf::from(git(&path, &["rev-parse", "--absolute-git-dir"]));
    let private = admin.join("private-note");
    fs::write(&private, "private work").unwrap();
    ok(&f.uaw(&["release", "parent-metadata"]));
    let out = f.apply();
    ok(&out);
    assert!(stderr(&out).contains("unexpected private worktree metadata"));
    assert_eq!(fs::read_to_string(private).unwrap(), "private work");
    assert!(path.join("vendor/child module/Tracked").is_file());
}

#[test]
fn ordinary_gc_retains_unexpected_private_metadata_and_operations() {
    let f = Fixture::new();
    let path = f.cold("private-admin");
    let admin = PathBuf::from(git(&path, &["rev-parse", "--absolute-git-dir"]));
    let private = admin.join("private-note");
    fs::write(&private, "private work").unwrap();
    ok(&f.uaw(&["release", "private-admin"]));
    let out = f.apply();
    ok(&out);
    assert!(stderr(&out).contains("unexpected private worktree metadata"));
    assert_eq!(fs::read_to_string(&private).unwrap(), "private work");
    fs::remove_file(private).unwrap();
    let marker = admin.join("index.lock");
    fs::write(&marker, "in-progress operation").unwrap();
    let out = f.apply();
    ok(&out);
    assert!(path.exists());
    fs::remove_file(marker).unwrap();
    ok(&f.apply());
    assert!(!path.exists());
}
