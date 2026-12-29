use crate::{Repo, git, git_str, output};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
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
            ensure!(info.is_file(), "invalid EditorInstance.json entry");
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
                #[cfg(not(unix))]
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
                ensure!(info.is_file(), "unexpected Unity state entry: {marker}");
                files.push(p);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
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

pub(crate) fn git_remove(repo: &Repo, path: &Path) -> Result<()> {
    git(
        &repo.main,
        &[
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--"),
            path.as_os_str(),
        ],
    )?;
    Ok(())
}

#[cfg(unix)]
fn validate_generated(path: &Path, device: u64) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let info = fs::symlink_metadata(path)?;
    ensure!(info.dev() == device, "nested volume under generated files");
    ensure!(
        info.is_file() || info.is_dir(),
        "symlink or special file under generated paths"
    );
    if info.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            ensure!(
                entry.file_name() != ".git",
                "nested repository under generated files"
            );
            validate_generated(&entry.path(), device)?;
        }
    }
    Ok(())
}

pub(crate) fn ensure_removable(repo: &Repo, worktree: &Path, initial_head: &str) -> Result<()> {
    let r = registrations(&repo.main)?
        .into_iter()
        .find(|r| r.path == worktree)
        .context("unregistered worktree")?;
    ensure!(!r.locked, "Git worktree is locked");
    ensure!(
        git_str(worktree, &["rev-parse", "--verify", "HEAD"])? == initial_head,
        "checkout head changed (a commit or reset may hold work)"
    );
    let indexed = git(
        worktree,
        &[
            OsStr::new("ls-files"),
            OsStr::new("--stage"),
            OsStr::new("-z"),
        ],
    )?;
    ensure!(
        !indexed
            .split(|x| *x == 0)
            .any(|entry| entry.starts_with(b"160000 ")),
        "submodules require manual cleanup; no forced removal"
    );

    let flags = git(
        worktree,
        &[OsStr::new("ls-files"), OsStr::new("-v"), OsStr::new("-z")],
    )?;
    ensure!(
        !flags.split(|x| *x == 0).any(|entry| {
            entry
                .first()
                .is_some_and(|flag| *flag == b'S' || flag.is_ascii_lowercase())
        }),
        "index has skip-worktree or assume-unchanged paths"
    );
    for name in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
        "index.lock",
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
        ensure!(
            fs::symlink_metadata(&generated)?.is_dir(),
            "generated directory is not a real directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            validate_generated(&generated, fs::metadata(worktree)?.dev())?;
        }
        #[cfg(not(unix))]
        bail!("automatic removal of ignored files is not supported on this platform");
    }
    editor_closed(worktree)?;
    Ok(())
}
