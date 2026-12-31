use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

mod cache;
mod safety;
#[cfg(windows)]
mod windows;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Any directory in the repository.
    #[arg(long, global = true, default_value = ".")]
    repo: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Snapshot an imported project at the head of the main worktree.
    Seed {
        /// Build target label. Use the same label when acquiring a worktree.
        #[arg(long, default_value = "default")]
        target: String,
    },
    /// Create a managed Git worktree and optionally give it a warm Library.
    Acquire {
        name: String,
        #[arg(long, default_value = "HEAD")]
        base: String,
        #[arg(long, default_value = "default")]
        target: String,
        /// Use a regular checkout without a seeded Library.
        #[arg(long)]
        cold: bool,
        /// Initialize the Git submodules needed by this checkout.
        #[arg(long)]
        init_submodules: bool,
        /// Do not collect old released worktrees after a successful checkout.
        #[arg(long)]
        no_gc: bool,
        /// Grace period for automatically removing released worktrees.
        #[arg(long, default_value_t = 30)]
        grace_minutes: u64,
    },
    /// Run a program in a managed worktree while holding its session lock.
    Run {
        name: String,
        #[arg(required = true, last = true)]
        command: Vec<OsString>,
    },
    /// Mark a managed worktree finished; fails if a managed process is running.
    Release { name: String },
    /// Show managed worktrees.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Preview eligible worktrees unless --apply is passed.
    Gc {
        #[arg(long)]
        apply: bool,
        #[arg(long, default_value_t = 30)]
        grace_minutes: u64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    directory: String,
    fingerprint: String,
    target: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    initial_head: String,
    released_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modules: Option<safety::ModuleBaselines>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    snapshot: Option<Snapshot>,
    entries: BTreeMap<String, Entry>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            snapshot: None,
            entries: BTreeMap::new(),
        }
    }
}

pub(crate) struct Repo {
    pub(crate) main: PathBuf,
    main_common: PathBuf,
    pub(crate) worktrees: PathBuf,
    meta: PathBuf,
}

// Git hooks can export the caller's index, checkout and object paths. Keep
// credentials and user configuration, but let Git discover the target tree.
fn checkout_command(program: &OsStr) -> Command {
    let mut command = Command::new(program);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_GRAFT_FILE",
        "GIT_SHALLOW_FILE",
    ] {
        command.env_remove(key);
    }
    command
}

fn output(path: &Path, args: &[&OsStr]) -> Result<Output> {
    checkout_command(OsStr::new("git"))
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .with_context(|| format!("could not run Git at {}", path.display()))
}

pub(crate) fn git(path: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let out = output(path, args)?;
    ensure!(
        out.status.success(),
        "git {} failed: {}",
        args.iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

pub(crate) fn git_str(path: &Path, args: &[&str]) -> Result<String> {
    Ok(
        String::from_utf8(git(path, &args.iter().map(OsStr::new).collect::<Vec<_>>())?)?
            .trim_end_matches('\n')
            .to_owned(),
    )
}

fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    return dunce::canonicalize(path);
    #[cfg(not(windows))]
    path.canonicalize()
}

pub(crate) fn plain(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    if windows::is_reparse(meta) {
        return false;
    }
    !meta.is_symlink()
}

fn real_dir(path: &Path, create: bool) -> Result<()> {
    if create {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).with_context(|| format!("create {}", path.display())),
        }
    }
    ensure!(
        fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && plain(&m)),
        "not a real directory: {}",
        path.display()
    );
    Ok(())
}

fn lock_file(path: &Path) -> Result<File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && plain(&metadata),
        "not a regular lock file"
    );
    Ok(file)
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
        "names must be 1–64 ASCII letters, digits, underscores or hyphens and start alphanumerically"
    );
    Ok(())
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

impl Repo {
    fn open(cwd: &Path) -> Result<Self> {
        ensure!(
            git_str(cwd, &["rev-parse", "--is-bare-repository"])? == "false",
            "a non-bare Git repository is required"
        );
        let common = canonical_path(Path::new(&git_str(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?))?;
        let main_path = safety::registrations(cwd)?
            .into_iter()
            .next()
            .context("Git did not report a main worktree")?
            .path;
        let main = canonical_path(&main_path)?;
        ensure!(
            common == main.join(".git"),
            "the main worktree must have a regular .git directory"
        );
        let meta = common.join("unity-agent-worktree");
        real_dir(&meta, true)?;
        let initialization = lock_file(&meta.join("state.lock"))?;
        initialization.lock()?;
        let mut name = main
            .file_name()
            .context("repository must not be the root directory")?
            .to_os_string();
        name.push(".uaw-worktrees");
        let worktrees = main.parent().context("missing parent")?.join(name);
        real_dir(&worktrees, true)?;
        let marker = worktrees.join(".uaw-owner");
        let repo = Self {
            main,
            main_common: common,
            meta,
            worktrees,
        }
        .with_marker(&marker)?;
        drop(initialization);
        Ok(repo)
    }

    fn with_marker(self, marker: &Path) -> Result<Self> {
        let owner = self
            .main_common
            .to_str()
            .context("repository path is not UTF-8")?;
        if !marker.exists() {
            ensure!(
                fs::read_dir(&self.worktrees)?.next().is_none(),
                "worktree directory already contains unowned data: {}",
                self.worktrees.display()
            );
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(marker)
        {
            Ok(mut file) => {
                file.write_all(owner.as_bytes())?;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        ensure!(
            fs::symlink_metadata(marker)?.is_file()
                && plain(&fs::symlink_metadata(marker)?)
                && fs::read_to_string(marker)? == owner,
            "worktree directory belongs to another checkout or has an invalid owner marker"
        );
        Ok(self)
    }

    fn lock(&self) -> Result<File> {
        let file = lock_file(&self.meta.join("state.lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn lease(&self, name: &str) -> Result<File> {
        validate_name(name)?;
        lock_file(&self.meta.join(format!("lease-{name}")))
    }

    fn state(&self) -> Result<State> {
        let path = self.meta.join("state.json");
        let state: State = match fs::symlink_metadata(&path) {
            Ok(info) => {
                ensure!(
                    info.is_file() && plain(&info),
                    "state.json is not a regular file"
                );
                serde_json::from_reader(File::open(&path)?).context("invalid state file")?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e.into()),
        };
        ensure!(state.version == 1, "unsupported state format");
        for name in state.entries.keys() {
            validate_name(name)?;
        }
        if let Some(snapshot) = &state.snapshot {
            ensure!(
                snapshot.directory.starts_with("snapshot-")
                    && snapshot
                        .directory
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
                "invalid snapshot directory"
            );
        }
        Ok(state)
    }

    fn save(&self, state: &State) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(&self.meta)?;
        serde_json::to_writer_pretty(tmp.as_file_mut(), state)?;
        tmp.as_file_mut().write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.meta.join("state.json"))?;
        Ok(())
    }

    fn entry_path(&self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        let path = self.worktrees.join(name);
        real_dir(&path, false)?;
        ensure!(
            canonical_path(&path)? == path,
            "managed checkout path changed"
        );
        let branch = format!("refs/heads/uaw/{name}");
        let r = safety::registrations(&self.main)?
            .into_iter()
            .find(|r| canonical_path(&r.path).is_ok_and(|p| p == path))
            .context("managed checkout is no longer registered in Git")?;
        ensure!(
            r.branch.as_deref() == Some(branch.as_str()),
            "managed branch changed"
        );
        ensure!(!r.prunable, "checkout is marked prunable");
        Ok(path)
    }
}

fn fingerprint(project: &Path, target: &str) -> Result<String> {
    let mut digest = Sha256::new();
    for key in [std::env::consts::OS, std::env::consts::ARCH, target] {
        digest.update((key.len() as u64).to_le_bytes());
        digest.update(key);
    }
    for (name, optional) in [
        ("ProjectSettings/ProjectVersion.txt", false),
        ("Packages/manifest.json", false),
        ("Packages/packages-lock.json", true),
    ] {
        let file = project.join(name);
        match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() && plain(&meta) => {
                let bytes = fs::read(&file)?;
                digest.update([1]);
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(bytes);
            }
            Err(e) if optional && e.kind() == ErrorKind::NotFound => digest.update([0]),
            Ok(_) => bail!("{name} must be a regular file"),
            Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn status_clean(path: &Path) -> Result<()> {
    ensure!(
        git_str(
            path,
            &[
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=none"
            ]
        )?
        .is_empty(),
        "commit or move the donor's tracked and untracked changes before seeding"
    );
    Ok(())
}

fn verify_source_inputs(main: &Path) -> Result<()> {
    safety::check_index_flags(main, &["Assets", "Packages", "ProjectSettings"])?;
    let ignored = git_str(
        main,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--",
            "Assets",
            "Packages",
            "ProjectSettings",
        ],
    )?;
    ensure!(
        ignored.is_empty(),
        "ignored content inside Assets, Packages or ProjectSettings could poison the Unity cache"
    );
    safety::verify_import_tree(main)?;
    Ok(())
}

fn seed(repo: &Repo, state: &mut State, target: String) -> Result<()> {
    status_clean(&repo.main)?;
    safety::editor_closed(&repo.main)?;
    let before = git_str(&repo.main, &["rev-parse", "HEAD"])?;
    let key = fingerprint(&repo.main, &target)?;
    let source = repo.main.join("Library");
    real_dir(&source, false)?;
    ensure!(
        fs::symlink_metadata(source.join("ArtifactDB")).is_ok_and(|e| e.is_file()),
        "not a completed Unity import (Library/ArtifactDB is missing)"
    );
    verify_source_inputs(&repo.main)?;
    let tmp = tempfile::Builder::new()
        .prefix("snapshot-")
        .tempdir_in(&repo.meta)?;
    cache::clone_library(&source, tmp.path())?;
    safety::editor_closed(&repo.main)?;
    status_clean(&repo.main)?;
    verify_source_inputs(&repo.main)?;
    ensure!(
        before == git_str(&repo.main, &["rev-parse", "HEAD"])?
            && key == fingerprint(&repo.main, &target)?,
        "the donor changed during seeding"
    );
    let name = tmp
        .path()
        .file_name()
        .and_then(OsStr::to_str)
        .context("invalid snapshot path")?;
    let old = state.snapshot.replace(Snapshot {
        directory: name.to_owned(),
        fingerprint: key,
        target,
    });
    repo.save(state)?;
    let saved = tmp.keep();
    if let Some(old) = old {
        let path = repo.meta.join(old.directory);
        if let Err(err) = safety::remove_previous_snapshot(&repo.meta, &path) {
            eprintln!("could not remove previous generated snapshot: {err:#}");
        }
    }
    eprintln!("seed saved ({})", saved.display());
    Ok(())
}

fn acquire(
    repo: &Repo,
    state: &mut State,
    name: &str,
    base: &str,
    target: &str,
    cold: bool,
    init_submodules: bool,
) -> Result<PathBuf> {
    validate_name(name)?;
    ensure!(!state.entries.contains_key(name), "name is already managed");
    let path = repo.worktrees.join(name);
    ensure!(
        fs::symlink_metadata(&path).is_err_and(|e| e.kind() == ErrorKind::NotFound),
        "checkout path already exists"
    );
    let snap = if cold {
        None
    } else {
        let s = state
            .snapshot
            .clone()
            .context("no cache snapshot; run seed, or pass --cold")?;
        ensure!(s.target == target, "snapshot target label differs");
        let source = repo.meta.join(&s.directory);
        real_dir(&source, false)?;
        Some((s, source))
    };
    let sha = git_str(
        &repo.main,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )?;
    ensure!(
        !sha.is_empty() && sha.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid Git object name"
    );
    let branch = format!("uaw/{name}");
    let reference = format!("refs/heads/{branch}");
    let exists = output(
        &repo.main,
        &[
            "show-ref".as_ref(),
            "--verify".as_ref(),
            "--quiet".as_ref(),
            reference.as_ref(),
        ],
    )?;
    ensure!(
        exists.status.code() == Some(1),
        "branch {branch} already exists or could not be checked"
    );
    let lease = repo.lease(name)?;
    lease.try_lock().context("session is locked")?;
    // Keep setup provisional. Never delete or reset a named branch on failure.
    if let Err(err) = git(
        &repo.main,
        &[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            path.as_os_str(),
            OsStr::new(&sha),
        ],
    ) {
        // A failing post-checkout hook can leave a registered, detached worktree.
        if !fs::symlink_metadata(&path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
            && let Err(remove) = safety::rollback_acquire(repo, &path, &sha, None, None)
        {
            eprintln!(
                "could not roll back checkout at {}: {remove:#}; retained for manual review",
                path.display()
            );
        }
        return Err(err).context("could not create checkout");
    }
    let mut attached = false;
    let mut new_modules = None;
    let result = (|| -> Result<()> {
        let dst = path.join("Library");
        if let Some((snap, _)) = &snap {
            ensure!(
                fingerprint(&path, target)? == snap.fingerprint,
                "Unity version or package manifest/lock differs; seed a matching project or pass --cold"
            );
            let ignore = output(
                &path,
                &[
                    OsStr::new("check-ignore"),
                    OsStr::new("-q"),
                    OsStr::new("--"),
                    OsStr::new("Library/"),
                ],
            )?;
            ensure!(ignore.status.success(), "the checkout must ignore Library/");
            ensure!(
                fs::symlink_metadata(&dst).is_err_and(|e| e.kind() == ErrorKind::NotFound),
                "checkout already has a Library"
            );
        }
        if init_submodules {
            // A post-checkout hook may already have populated this directory.
            // Only this invocation's new module store can qualify for rollback.
            let modules = PathBuf::from(git_str(&path, &["rev-parse", "--absolute-git-dir"])?)
                .join("modules");
            if fs::symlink_metadata(&modules).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
                new_modules = Some(modules);
            }
            git_str(&path, &["submodule", "update", "--init", "--recursive"])?;
        }
        // Only establish a baseline for private modules created by this acquisition,
        // before the worktree is handed to an agent or its final checkout hook runs.
        let modules = if new_modules.is_some() {
            match safety::capture_module_baselines(repo, &path) {
                Ok(baseline) if !baseline.is_empty() => Some(baseline),
                Ok(_) => None,
                Err(err) => {
                    eprintln!("submodule automatic cleanup unavailable: {err:#}");
                    None
                }
            }
        } else {
            None
        };
        if let Some((snap, source)) = snap {
            ensure!(
                !init_submodules || fingerprint(&path, target)? == snap.fingerprint,
                "Unity inputs changed during submodule setup"
            );
            let stage = tempfile::Builder::new()
                .prefix(".uaw-library-")
                .tempdir_in(&path)?;
            cache::clone_library(&source, stage.path())?;
            ensure!(
                fs::symlink_metadata(&dst).is_err_and(|e| e.kind() == ErrorKind::NotFound),
                "Library appeared during checkout"
            );
            cache::install_library(stage.path(), &dst)?;
        }
        ensure!(
            git_str(&path, &["rev-parse", "HEAD"])? == sha
                && git_str(&path, &["rev-parse", "--symbolic-full-name", "HEAD"])? == "HEAD",
            "checkout HEAD changed during setup"
        );
        git_str(
            &path,
            &[
                "switch",
                "--no-track",
                "--no-recurse-submodules",
                "-c",
                &branch,
            ],
        )?;
        attached = true;
        state.entries.insert(
            name.to_owned(),
            Entry {
                initial_head: sha.clone(),
                released_at: None,
                modules,
            },
        );
        repo.save(state)
    })();
    if let Err(err) = result {
        state.entries.remove(name);
        let expected = attached.then_some(reference.as_str());
        if let Err(remove) =
            safety::rollback_acquire(repo, &path, &sha, expected, new_modules.as_deref())
        {
            eprintln!(
                "could not roll back checkout at {}: {remove:#}; retained for manual review",
                path.display()
            );
        }
        return if attached {
            Err(err).context(format!(
                "could not initialize checkout; branch {branch} was retained"
            ))
        } else {
            Err(err).context("could not initialize checkout")
        };
    }
    Ok(path)
}

fn gc(repo: &Repo, state: &mut State, apply: bool, grace_minutes: u64) -> Result<()> {
    let current_time = now()?;
    let names: Vec<_> = state.entries.keys().cloned().collect();
    let mut failures = 0;
    for name in names {
        let entry = state.entries[&name].clone();
        let outcome = (|| -> Result<(File, Option<(PathBuf, safety::RemovalMode)>)> {
            let since = entry.released_at.context("session is not released")?;
            ensure!(
                current_time
                    .checked_sub(since)
                    .is_some_and(|age| age >= grace_minutes.saturating_mul(60)),
                "release grace period has not elapsed"
            );
            let lease = repo.lease(&name)?;
            lease.try_lock().context("session is locked")?;
            let expected = repo.worktrees.join(&name);
            if fs::symlink_metadata(&expected).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
                // A manual removal or failed state write can leave a released entry.
                // Never prune Git registrations or forget a path that still exists.
                let branch = format!("refs/heads/uaw/{name}");
                ensure!(
                    !safety::registrations(&repo.main)?.iter().any(|r| {
                        r.path == expected || r.branch.as_deref() == Some(branch.as_str())
                    }),
                    "missing checkout still has a Git registration"
                );
                return Ok((lease, None));
            }
            let path = repo.entry_path(&name)?;
            let mode =
                safety::ensure_removable(repo, &path, &entry.initial_head, entry.modules.as_ref())?;
            Ok((lease, Some((path, mode))))
        })();
        let (_lease, candidate) = match outcome {
            Ok(candidate) => candidate,
            Err(reason) => {
                if apply {
                    eprintln!("kept {name}: {reason:#}");
                } else {
                    println!("kept\t{name}\t{reason:#}");
                }
                continue;
            }
        };
        if !apply {
            if candidate.is_some() {
                println!("eligible\t{name}");
            } else {
                println!("stale\t{name}\tcheckout and registration are absent");
            }
            continue;
        }
        if let Some((path, mode)) = candidate {
            // Do not begin an irreversible removal if the registry is not writable.
            repo.save(state)
                .context("cannot persist registry; refusing checkout removal")?;
            // Revalidate the force exception immediately before deleting.
            let result = if mode == safety::RemovalMode::PrivateSubmodules {
                safety::ensure_removable(repo, &path, &entry.initial_head, entry.modules.as_ref())
                    .and_then(|current| {
                        ensure!(current == mode, "submodule cleanup mode changed");
                        safety::git_remove(repo, &path, mode)
                    })
            } else {
                safety::git_remove(repo, &path, mode)
            };
            if let Err(reason) = result {
                failures += 1;
                eprintln!("kept {name}: {reason:#}");
                continue;
            }
            state.entries.remove(&name);
            repo.save(state).with_context(|| format!(
                "removed {name} (branch retained), but could not save registry; retry gc after restoring state access"
            ))?;
            eprintln!("removed {name} (branch retained)");
        } else {
            state.entries.remove(&name);
            repo.save(state)
                .with_context(|| format!("cannot forget stale registry entry {name}"))?;
            eprintln!("forgot stale entry {name} (branch retained)");
        }
    }
    ensure!(failures == 0, "{failures} Git removals failed");
    Ok(())
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    let repo = Repo::open(&cli.repo)?;
    let lock = repo.lock()?;
    let mut state = repo.state()?;
    match cli.command {
        Action::Seed { target } => seed(&repo, &mut state, target)?,
        Action::Acquire {
            name,
            base,
            target,
            cold,
            init_submodules,
            no_gc,
            grace_minutes,
        } => {
            let path = acquire(
                &repo,
                &mut state,
                &name,
                &base,
                &target,
                cold,
                init_submodules,
            )?;
            if !no_gc && let Err(err) = gc(&repo, &mut state, true, grace_minutes) {
                eprintln!("checkout created; cleanup reported: {err:#}");
            }
            println!("{}", path.display());
        }
        Action::Run { name, command } => {
            let entry = state
                .entries
                .get(&name)
                .context("unknown managed worktree")?;
            ensure!(entry.released_at.is_none(), "session was already released");
            let path = repo.entry_path(&name)?;
            let lease = repo.lease(&name)?;
            lease
                .try_lock_shared()
                .context("session is locked for cleanup")?;
            drop(lock);
            let (program, args) = command
                .split_first()
                .ok_or_else(|| anyhow!("command required"))?;
            let result = checkout_command(program)
                .args(args)
                .env("PWD", &path)
                .current_dir(path)
                .status()?;
            drop(lease);
            return Ok(result.code().unwrap_or(1));
        }
        Action::Release { name } => {
            let path = repo.entry_path(&name)?;
            let lease = repo.lease(&name)?;
            lease.try_lock().context("session is still in use")?;
            safety::editor_closed(&path)?;
            let entry = state
                .entries
                .get_mut(&name)
                .context("unknown managed worktree")?;
            if entry.released_at.is_none() {
                entry.released_at = Some(now()?);
                repo.save(&state)?;
            }
        }
        Action::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                for (name, e) in &state.entries {
                    println!(
                        "{name}\t{}\t{}",
                        if e.released_at.is_some() {
                            "released"
                        } else {
                            "active"
                        },
                        repo.worktrees.join(name).display()
                    );
                }
            }
        }
        Action::Gc {
            apply,
            grace_minutes,
        } => gc(&repo, &mut state, apply, grace_minutes)?,
    }
    Ok(0)
}

fn main() {
    match real_main() {
        Ok(code) if code != 0 => std::process::exit(code),
        Ok(_) => {}
        Err(err) => {
            eprintln!("uaw: {err:#}");
            std::process::exit(1);
        }
    }
}
