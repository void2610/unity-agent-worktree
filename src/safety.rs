use crate::{Repo, canonical_path, git, git_str, output, plain};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(crate) struct Registration {
    pub(crate) path: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) prunable: bool,
    locked: bool,
}

pub(crate) fn registrations(path: &Path) -> Result<Vec<Registration>> {
    let raw = git(
        path,
        &[
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
            OsStr::new("-z"),
        ],
    )?;
    let mut all = vec![];
    let mut current = None::<Registration>;
    for field in raw.split(|b| *b == 0) {
        let value = std::str::from_utf8(field).context("non-UTF-8 Git worktree metadata")?;
        if let Some(p) = value.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                all.push(entry);
            }
            current = Some(Registration {
                path: PathBuf::from(p),
                ..Registration::default()
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(b) = value.strip_prefix("branch ") {
                entry.branch = Some(b.to_owned());
            }
            if value == "locked" || value.starts_with("locked ") {
                entry.locked = true;
            }
            if value == "prunable" || value.starts_with("prunable ") {
                entry.prunable = true;
            }
        }
    }
    if let Some(entry) = current {
        all.push(entry);
    }
    Ok(all)
}

pub(crate) fn editor_closed(project: &Path) -> Result<()> {
    let instance = project.join("Library/EditorInstance.json");
    match fs::symlink_metadata(&instance) {
        Ok(info) => {
            ensure!(
                info.is_file() && plain(&info),
                "invalid EditorInstance.json entry"
            );
            let j: serde_json::Value = serde_json::from_reader(fs::File::open(instance)?)
                .context("unable to validate Unity editor state")?;
            let pid = j.get("process_id").or_else(|| j.get("pid"));
            if let Some(pid) = pid
                .and_then(serde_json::Value::as_i64)
                .and_then(|p| i32::try_from(p).ok())
                .filter(|&p| p > 0)
            {
                #[cfg(unix)]
                {
                    // Signal zero checks existence/permissions without sending a signal.
                    let status = unsafe { libc::kill(pid, 0) };
                    ensure!(
                        status != 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
                        "Unity editor PID {pid} may still be live"
                    );
                }
                #[cfg(windows)]
                ensure!(
                    crate::windows::pid_gone(pid)?,
                    "Unity editor PID {pid} may still be live"
                );
                #[cfg(not(any(unix, windows)))]
                bail!("cannot verify Unity editor PID {pid} on this platform");
            } else {
                bail!(
                    "unknown Unity EditorInstance.json format; close the editor and review the marker"
                );
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let markers = [
        "Temp/UnityLockfile",
        "Library/ArtifactDB",
        "Library/SourceAssetDB",
        "Library/DataStore/uds.db",
    ];
    let mut files = Vec::new();
    for marker in markers {
        let p = project.join(marker);
        match fs::symlink_metadata(&p) {
            Ok(info) => {
                ensure!(
                    info.is_file() && plain(&info),
                    "unexpected Unity state entry: {marker}"
                );
                files.push(p);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    #[cfg(windows)]
    {
        let _handles = files
            .iter()
            .map(|p| crate::windows::probe_idle_file(p))
            .collect::<Result<Vec<_>>>()?;
    }
    #[cfg(not(windows))]
    if !files.is_empty() {
        #[cfg(target_os = "macos")]
        let lsof = "/usr/sbin/lsof";
        #[cfg(not(target_os = "macos"))]
        let lsof = "lsof";
        let out = std::process::Command::new(lsof)
            .args(["-t", "--"])
            .args(files)
            .output()
            .context("could not run lsof; refusing to assume Unity is closed")?;
        ensure!(
            out.status.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty(),
            "Unity database or lock appears open, or lsof could not verify it"
        );
    }
    Ok(())
}

fn check_location(repo: &Repo, path: &Path) -> Result<()> {
    ensure!(
        path.parent() == Some(repo.worktrees.as_path())
            && canonical_path(path)? == path
            && plain(&fs::symlink_metadata(path)?),
        "refusing to remove a path outside the managed worktree root"
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalMode {
    Ordinary,
    PrivateSubmodules,
}

pub(crate) fn git_remove(repo: &Repo, path: &Path, mode: RemovalMode) -> Result<()> {
    check_location(repo, path)?;
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    // One force is required for a private initialized submodule; never override a Git lock.
    if mode == RemovalMode::PrivateSubmodules {
        args.push(OsStr::new("--force"));
    }
    args.extend([OsStr::new("--"), path.as_os_str()]);
    git(&repo.main, &args)?;
    Ok(())
}

#[derive(Default)]
struct CheckoutLinks<'a> {
    symlinks: BTreeMap<PathBuf, &'a str>,
    modules: BTreeMap<PathBuf, &'a str>,
}

fn validate_generated(path: &Path, checkout: &Path) -> Result<()> {
    validate_tree(path, checkout, None)
}

// Git deliberately omits .git directories from status, even one created
// inside an otherwise tracked folder. Inspect the actual directory tree too.
fn validate_tree(path: &Path, checkout: &Path, links: Option<&CheckoutLinks<'_>>) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    ensure!(path.starts_with(checkout), "path escaped checkout");
    let info = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    ensure!(
        info.dev() == fs::metadata(checkout)?.dev(),
        "nested volume in checkout"
    );
    // Git stores the link text verbatim. Its destination can be missing
    // until submodule init, or entirely outside the provisional checkout.
    // Never stat, canonicalize or traverse that destination.
    if info.is_symlink()
        && let Some(oid) = links.and_then(|s| s.symlinks.get(path))
    {
        let target = fs::read_link(path)?;
        let blob = git(
            checkout,
            &[
                OsStr::new("--no-replace-objects"),
                OsStr::new("cat-file"),
                OsStr::new("blob"),
                OsStr::new(oid),
            ],
        )?;
        ensure!(
            target.as_os_str().as_encoded_bytes() == blob,
            "tracked symlink changed: {}",
            path.display()
        );
        return Ok(());
    }
    ensure!(plain(&info), "link or reparse point in checkout");
    ensure!(
        info.is_file() || info.is_dir(),
        "symlink or special file in checkout"
    );
    if info.is_dir() && !links.is_some_and(|s| s.modules.contains_key(path)) {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case(".git") {
                ensure!(
                    links.is_some() && path == checkout && entry.file_name() == ".git",
                    "unexpected nested repository"
                );
                continue;
            }
            validate_tree(&entry.path(), checkout, links)?;
        }
    }
    Ok(())
}

// Git status can look clean when tracked changes have been hidden in the index.
pub(crate) fn check_index_flags(worktree: &Path, paths: &[&str]) -> Result<()> {
    let mut args = vec![
        OsStr::new("ls-files"),
        OsStr::new("-v"),
        OsStr::new("-z"),
        OsStr::new("--"),
    ];
    args.extend(paths.iter().map(OsStr::new));
    let flags = git(worktree, &args)?;
    ensure!(
        !flags.split(|x| *x == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|flag| *flag == b'S' || flag.is_ascii_lowercase())
        }),
        "index has skip-worktree or assume-unchanged paths"
    );
    Ok(())
}

fn index_entries(worktree: &Path) -> Result<Vec<u8>> {
    git(
        worktree,
        &[
            OsStr::new("ls-files"),
            OsStr::new("--stage"),
            OsStr::new("-z"),
        ],
    )
}

fn checkout_links<'a>(path: &Path, index: &'a [u8]) -> Result<CheckoutLinks<'a>> {
    let mut links = CheckoutLinks::default();
    for record in index
        .split(|b| *b == 0)
        .filter(|r| r.starts_with(b"160000 ") || r.starts_with(b"120000 "))
    {
        let (header, relative) = std::str::from_utf8(record)?
            .split_once('\t')
            .context("invalid checkout link")?;
        let (mode, oid) = header
            .strip_suffix(" 0")
            .and_then(|s| s.split_once(' '))
            .context("unmerged checkout link")?;
        ensure!(
            !oid.is_empty() && oid.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid link object"
        );
        let child = path.join(relative);
        ensure!(
            child.starts_with(path) && child != path,
            "unsafe link path: {relative}"
        );
        if mode == "120000" {
            links.symlinks.insert(child, oid);
        } else {
            links.modules.insert(child, oid);
        }
    }
    Ok(links)
}

fn checked_status(worktree: &Path) -> Result<std::process::Output> {
    check_index_flags(worktree, &[])?;
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
        "index.lock",
        "HEAD.lock",
    ] {
        let p = PathBuf::from(git_str(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        )?);
        ensure!(
            fs::symlink_metadata(p).is_err_and(|e| e.kind() == ErrorKind::NotFound),
            "Git operation is in progress ({name})"
        );
    }
    let raw = output(
        worktree,
        &[
            OsStr::new("-c"),
            OsStr::new("core.fsmonitor=false"),
            OsStr::new("-c"),
            OsStr::new("core.untrackedCache=false"),
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=all"),
            OsStr::new("--ignored=matching"),
            OsStr::new("--ignore-submodules=none"),
        ],
    )?;
    ensure!(raw.status.success(), "Git could not verify checkout status");
    Ok(raw)
}

pub(crate) fn verify_import_tree(main: &Path) -> Result<()> {
    let index = index_entries(main)?;
    let links = checkout_links(main, &index)?;
    let inputs = ["Assets", "Packages", "ProjectSettings"];
    for name in inputs {
        let root = main.join(name);
        match fs::symlink_metadata(&root) {
            Ok(_) => validate_tree(&root, main, Some(&links))?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    for (child, commit) in &links.modules {
        if inputs.iter().any(|name| child.starts_with(main.join(name))) {
            verify_import_module(child, commit)?;
        }
    }
    Ok(())
}

fn verify_import_module(path: &Path, commit: &str) -> Result<()> {
    ensure!(
        plain(&fs::symlink_metadata(path)?) && canonical_path(path)? == path,
        "unsafe Unity input submodule: {}",
        path.display()
    );
    let top = git_str(path, &["rev-parse", "--show-toplevel"])?;
    ensure!(
        canonical_path(Path::new(&top))? == path,
        "Unity input submodule is not initialized: {}",
        path.display()
    );
    ensure!(
        git_str(path, &["rev-parse", "HEAD"])? == commit,
        "Unity input submodule commit differs: {}",
        path.display()
    );
    let status = checked_status(path)
        .with_context(|| format!("cannot verify Unity input submodule {}", path.display()))?;
    ensure!(
        status.stdout.is_empty() && status.stderr.is_empty(),
        "Unity input submodule contains changed, untracked, ignored files or warnings: {}",
        path.display()
    );
    let index = index_entries(path)?;
    let links = checkout_links(path, &index)?;
    validate_tree(path, path, Some(&links))?;
    for (child, commit) in &links.modules {
        verify_import_module(child, commit)?;
    }
    Ok(())
}

pub(crate) type ModuleBaselines = BTreeMap<String, String>;

struct ModuleAudit<'a> {
    root: &'a Path,
    capture: bool,
    observed: ModuleBaselines,
}

impl<'a> ModuleAudit<'a> {
    fn new(root: &'a Path, capture: bool) -> Self {
        Self {
            root,
            capture,
            observed: BTreeMap::new(),
        }
    }
}

// Fingerprint private Git metadata, including refs, tag objects, config, hooks
// and every object pack. The index is checked separately; nested
// modules are visited recursively, not counted twice.
fn verify_clone_refs(worktree: &Path) -> Result<()> {
    let refs = git_str(worktree, &["for-each-ref", "--format=%(refname)"])?;
    ensure!(
        refs.lines().all(|r| r.starts_with("refs/heads/")
            || r.starts_with("refs/remotes/")
            || r.starts_with("refs/tags/")),
        "submodule contains non-clone refs"
    );
    let heads = git_str(
        worktree,
        &[
            "for-each-ref",
            "--format=%(objectname) %(upstream)",
            "refs/heads",
        ],
    )?;
    ensure!(
        heads.lines().count() <= 1,
        "submodule contains multiple local branches"
    );
    for line in heads.lines() {
        let (object, upstream) = line
            .split_once(' ')
            .context("submodule local branch has no upstream")?;
        ensure!(
            upstream.starts_with("refs/remotes/")
                && git_str(worktree, &["rev-parse", "--verify", upstream])? == object,
            "submodule local branch differs from its upstream"
        );
    }
    Ok(())
}

fn private_module_fingerprint(admin: &Path) -> Result<String> {
    fn visit(root: &Path, path: &Path, digest: &mut Sha256) -> Result<()> {
        let info = fs::symlink_metadata(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(
                info.dev() == fs::metadata(root)?.dev(),
                "nested volume in submodule Git metadata"
            );
        }
        ensure!(
            plain(&info) && (info.is_file() || info.is_dir()),
            "unsafe submodule Git metadata: {}",
            path.display()
        );
        let relative = path.strip_prefix(root)?;
        if relative.components().count() == 1 {
            ensure!(
                matches!(
                    relative.to_str(),
                    Some(
                        "HEAD"
                            | "config"
                            | "config.worktree"
                            | "description"
                            | "index"
                            | "logs"
                            | "objects"
                            | "refs"
                            | "packed-refs"
                            | "hooks"
                            | "info"
                            | "shallow"
                            | "FETCH_HEAD"
                            | "ORIG_HEAD"
                            | "modules"
                    )
                ),
                "submodule contains unexpected private Git metadata: {}",
                relative.display()
            );
        }
        let name = relative.as_os_str().as_encoded_bytes();
        if relative == Path::new("index") {
            ensure!(info.is_file(), "submodule index is not a regular file");
            return Ok(());
        }
        if relative == Path::new("logs") {
            ensure!(info.is_dir(), "submodule logs are not a directory");
            validate_generated(path, root)?;
        }
        if relative == Path::new("modules") {
            ensure!(info.is_dir(), "nested module store is not a directory");
            return Ok(());
        }
        // Do not rely on metadata timestamps or size alone to prove private data unchanged.
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        digest.update([if info.is_dir() { 1 } else { 2 }]);
        if info.is_dir() {
            let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                visit(root, &entry.path(), digest)?;
            }
        } else {
            let mut file = fs::File::open(path)?;
            digest.update(info.len().to_le_bytes());
            let mut total = 0_u64;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
                total += count as u64;
            }
            ensure!(
                total == info.len() && file.metadata()?.modified()? == info.modified()?,
                "submodule Git metadata changed during verification"
            );
        }
        Ok(())
    }
    ensure!(
        fs::symlink_metadata(admin.join("objects/info/alternates"))
            .is_err_and(|e| e.kind() == ErrorKind::NotFound),
        "submodule uses an alternate object store"
    );
    let mut digest = Sha256::new();
    visit(admin, admin, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

pub(crate) fn capture_module_baselines(repo: &Repo, worktree: &Path) -> Result<ModuleBaselines> {
    let admin = worktree_admin(repo, worktree)?;
    let indexed = index_entries(worktree)?;
    let links = checkout_links(worktree, &indexed)?;
    let mut audit = ModuleAudit::new(worktree, true);
    inspect_submodules(worktree, &admin, &links, &mut audit)?;
    Ok(audit.observed)
}

// Any worktree removal also removes its private administration directory.
// Permit only verified Git bookkeeping plus the independently audited modules.
fn verify_removal_admin(admin: &Path, head: &str) -> Result<()> {
    fn empty_ref_tree(path: &Path) -> Result<()> {
        let info = fs::symlink_metadata(path)?;
        ensure!(
            info.is_dir() && plain(&info),
            "unexpected private ref metadata"
        );
        for entry in fs::read_dir(path)? {
            empty_ref_tree(&entry?.path())?;
        }
        Ok(())
    }
    for entry in fs::read_dir(admin)? {
        let entry = entry?;
        let path = entry.path();
        let info = fs::symlink_metadata(&path)?;
        ensure!(plain(&info), "unsafe private worktree metadata");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(
                info.dev() == fs::metadata(admin)?.dev(),
                "nested volume in private worktree metadata"
            );
        }
        match entry.file_name().to_str() {
            Some("HEAD" | "index" | "commondir" | "gitdir") => {
                ensure!(info.is_file(), "unexpected private Git file")
            }
            Some("ORIG_HEAD") => ensure!(
                info.is_file() && fs::read_to_string(&path)?.trim() == head,
                "private ORIG_HEAD differs from initial commit"
            ),
            Some("logs") => {
                ensure!(info.is_dir(), "unexpected private logs");
                validate_generated(&path, admin)?;
                for log in fs::read_dir(&path)? {
                    let log = log?;
                    let m = fs::symlink_metadata(log.path())?;
                    ensure!(
                        log.file_name() == "HEAD" && m.is_file() && plain(&m),
                        "unexpected private worktree log"
                    );
                }
            }
            Some("refs") => {
                validate_generated(&path, admin)?;
                empty_ref_tree(&path)?;
            }
            Some("modules") => ensure!(info.is_dir(), "unexpected private module metadata"),
            _ => bail!("unexpected private worktree metadata: {}", path.display()),
        }
    }
    Ok(())
}

pub(crate) fn ensure_removable(
    repo: &Repo,
    worktree: &Path,
    initial_head: &str,
    baselines: Option<&ModuleBaselines>,
) -> Result<RemovalMode> {
    let r = registrations(&repo.main)?
        .into_iter()
        .find(|r| canonical_path(&r.path).is_ok_and(|p| p == worktree))
        .context("unregistered worktree")?;
    ensure!(!r.locked, "Git worktree is locked");
    ensure!(
        git_str(worktree, &["rev-parse", "--verify", "HEAD"])? == initial_head,
        "checkout head changed (a commit or reset may hold work)"
    );
    let admin = worktree_admin(repo, worktree)?;
    verify_head_reflog(worktree, initial_head)?;
    let indexed = index_entries(worktree)?;
    let links = checkout_links(worktree, &indexed)?;
    let raw = checked_status(worktree)?;
    ensure!(
        raw.stderr.is_empty(),
        "Git emitted a checkout status warning"
    );
    let mut ignored_roots = std::collections::BTreeSet::new();
    for entry in raw.stdout.split(|x| *x == 0).filter(|s| !s.is_empty()) {
        ensure!(
            entry.starts_with(b"!! "),
            "checkout has tracked or untracked changes"
        );
        let path = std::str::from_utf8(&entry[3..]).context("non-UTF-8 ignored path")?;
        let (root, _) = path
            .split_once('/')
            .context("ignored file outside generated Unity directories")?;
        ensure!(
            matches!(root, "Library" | "Logs" | "Temp" | "obj"),
            "ignored path outside generated Unity directories: {path}"
        );
        ignored_roots.insert(root);
    }
    for root in ignored_roots {
        let generated = worktree.join(root);
        let info = fs::symlink_metadata(&generated)?;
        ensure!(
            info.is_dir() && plain(&info),
            "generated directory is not a real directory"
        );
    }
    // The ordinary Git status deliberately hides nested .git metadata.
    validate_tree(worktree, worktree, Some(&links))?;
    editor_closed(worktree)?;
    let mut audit = ModuleAudit::new(worktree, true);
    let has_modules = inspect_submodules(worktree, &admin, &links, &mut audit)?;
    verify_removal_admin(&admin, initial_head)?;
    if has_modules {
        ensure!(
            !audit.observed.is_empty() && baselines == Some(&audit.observed),
            "submodule private metadata changed or lacks an acquisition baseline; retained for manual review"
        );
        Ok(RemovalMode::PrivateSubmodules)
    } else {
        Ok(RemovalMode::Ordinary)
    }
}

pub(crate) fn remove_previous_snapshot(root: &Path, path: &Path) -> Result<()> {
    ensure!(
        path.parent() == Some(root) && canonical_path(path)? == path,
        "previous snapshot no longer lies in repository metadata"
    );
    validate_generated(path, root)?;
    fs::remove_dir_all(path)?;
    Ok(())
}

// Only the failure path of the still-locked acquire operation may reach this.
// Never deinit: it edits the superproject's shared config, and Git still
// refuses an ordinary removal while the per-worktree modules directory exists.
pub(crate) fn rollback_acquire(
    repo: &Repo,
    worktree: &Path,
    head: &str,
    branch: Option<&str>,
    new_modules: Option<&Path>,
) -> Result<()> {
    let admin = worktree_admin(repo, worktree)?;
    verify_head_reflog(worktree, head)?;
    let mut audit = ModuleAudit::new(worktree, false);
    let has_modules = pristine_tree(worktree, &admin, head, branch, &mut audit)?;
    let registration = registrations(&repo.main)?
        .into_iter()
        .find(|entry| canonical_path(&entry.path).is_ok_and(|p| p == worktree))
        .context("unregistered checkout")?;
    ensure!(
        !registration.locked && !registration.prunable && registration.branch.as_deref() == branch,
        "worktree registration changed or is locked"
    );
    verify_removal_admin(&admin, head)?;
    if !has_modules {
        return git_remove(repo, worktree, RemovalMode::Ordinary);
    }
    ensure!(
        new_modules == Some(admin.join("modules").as_path()),
        "module directory predates this initialization or changed location"
    );
    git_remove(repo, worktree, RemovalMode::PrivateSubmodules)
}

fn worktree_admin(repo: &Repo, worktree: &Path) -> Result<PathBuf> {
    check_location(repo, worktree)?;
    let admin = private_git_dir(worktree)?;
    ensure!(
        admin.parent() == Some(repo.main_common.join("worktrees").as_path()),
        "checkout has no private worktree metadata"
    );
    let back_pointer = fs::read_to_string(admin.join("gitdir"))?;
    ensure!(
        canonical_path(&admin.join(back_pointer.trim_end()))? == worktree.join(".git"),
        "Git metadata belongs to another checkout"
    );
    Ok(admin)
}

fn verify_head_reflog(worktree: &Path, head: &str) -> Result<()> {
    // Resetting to the starting commit can leave private commits in HEAD's reflog.
    let history = git_str(worktree, &["reflog", "show", "--format=%H", "HEAD"])?;
    ensure!(
        !history.is_empty() && history.lines().all(|commit| commit == head),
        "checkout HEAD reflog is missing or contains other commits"
    );
    // Worktree-only refs disappear with its private Git directory, unlike branch refs.
    ensure!(
        git_str(
            worktree,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/worktree",
                "refs/bisect",
                "refs/rewritten"
            ]
        )?
        .is_empty(),
        "checkout contains worktree-private refs"
    );
    Ok(())
}

fn private_git_dir(path: &Path) -> Result<PathBuf> {
    let marker = fs::symlink_metadata(path.join(".git"))?;
    ensure!(marker.is_file() && plain(&marker), "expected a Git file");
    let top = git_str(path, &["rev-parse", "--show-toplevel"])?;
    ensure!(
        canonical_path(Path::new(&top))? == path,
        "checkout root changed"
    );
    let dir = git_str(path, &["rev-parse", "--absolute-git-dir"])?;
    canonical_path(Path::new(&dir)).context("invalid worktree Git directory")
}

// Unlike gc, provisional rollback allows no ignored content, including
// Library/ and Temp/. Git status alone misses ignored files in a submodule,
// hidden index edits, and loose files under an unpopulated gitlink.
fn pristine_tree(
    path: &Path,
    admin: &Path,
    head: &str,
    branch: Option<&str>,
    audit: &mut ModuleAudit<'_>,
) -> Result<bool> {
    for entry in fs::read_dir(admin)? {
        let name = entry?.file_name();
        ensure!(
            name != "locked" && !name.to_string_lossy().ends_with(".lock"),
            "operation in progress in {}",
            admin.display()
        );
    }
    let index = index_entries(path)?;
    let links = checkout_links(path, &index)?;
    // Check every ancestor of each gitlink before entering a child repository.
    validate_tree(path, path, Some(&links))?;
    let has_modules = inspect_submodules(path, admin, &links, audit)?;
    ensure!(
        git_str(path, &["rev-parse", "HEAD"])? == head
            && git_str(path, &["rev-parse", "--symbolic-full-name", "HEAD"])?
                == branch.unwrap_or("HEAD"),
        "checkout HEAD changed"
    );
    let raw = checked_status(path)?;
    ensure!(
        raw.stdout.is_empty() && raw.stderr.is_empty(),
        "checkout contains changes, untracked or ignored files, or Git warnings"
    );
    editor_closed(path)?;
    Ok(has_modules)
}

fn inspect_submodules(
    path: &Path,
    admin: &Path,
    links: &CheckoutLinks<'_>,
    audit: &mut ModuleAudit<'_>,
) -> Result<bool> {
    let mut private_modules = BTreeSet::new();
    let modules = admin.join("modules");
    for (child, commit) in &links.modules {
        let relative = child.strip_prefix(path)?.display();
        ensure!(
            plain(&fs::symlink_metadata(child)?) && canonical_path(child)? == *child,
            "unsafe submodule path: {relative}"
        );
        if fs::read_dir(child)?.next().is_none() {
            continue;
        }
        let child_admin = private_git_dir(child)?;
        let common = git_str(
            child,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        ensure!(
            child_admin.starts_with(&modules)
                && child_admin != modules
                && canonical_path(Path::new(&common))? == child_admin,
            "submodule uses non-private Git metadata: {relative}"
        );
        // A private clone can contain a stash or local commits even if it
        // has returned to the original detached HEAD and a clean status.
        let registered = registrations(child)?;
        ensure!(
            registered.len() == 1
                && registered.iter().all(|r| !r.locked
                    && !r.prunable
                    && canonical_path(&r.path).is_ok_and(|p| p == *child || p == child_admin))
                && git_str(
                    child,
                    &[
                        "rev-list",
                        "-1",
                        "--all",
                        "--reflog",
                        "--not",
                        "HEAD",
                        "--remotes",
                    ]
                )?
                .is_empty(),
            "submodule contains private history or other worktrees: {relative}"
        );
        pristine_tree(child, &child_admin, commit, None, audit)
            .with_context(|| format!("cannot verify submodule {relative}"))?;
        if audit.capture {
            verify_clone_refs(child)?;
            let relative = child
                .strip_prefix(audit.root)?
                .to_str()
                .context("non-UTF-8 module path")?;
            let fingerprint = private_module_fingerprint(&child_admin)?;
            ensure!(
                audit
                    .observed
                    .insert(relative.to_owned(), fingerprint)
                    .is_none(),
                "duplicate module checkout"
            );
        }
        ensure!(
            private_modules.insert(child_admin),
            "submodules share Git metadata"
        );
    }
    verify_modules(&modules, &private_modules)
}

// A failed clone may leave empty directories, including the intermediate
// parts of a module name such as vendor/tool. Never remove metadata files
// belonging to a module that was not verified through its checkout.
fn verify_modules(root: &Path, verified: &BTreeSet<PathBuf>) -> Result<bool> {
    let info = match fs::symlink_metadata(root) {
        Ok(info) => info,
        Err(e) if e.kind() == ErrorKind::NotFound && verified.is_empty() => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        info.is_dir() && plain(&info),
        "unverified submodule metadata: {}",
        root.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(
            info.dev() == fs::metadata(root.parent().context("module store has no parent")?)?.dev(),
            "nested volume in module store"
        );
    }
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if verified.contains(&path) {
            let child = fs::symlink_metadata(&path)?;
            ensure!(
                child.is_dir() && plain(&child),
                "unsafe private module store"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                ensure!(child.dev() == info.dev(), "nested volume in module store");
            }
        } else {
            verify_modules(&path, verified)?;
        }
    }
    Ok(true)
}
