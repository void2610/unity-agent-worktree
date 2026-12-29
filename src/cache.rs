use anyhow::{Result, bail};
use std::path::Path;

#[cfg(any(target_os = "macos", windows))]
use anyhow::{Context, ensure};
#[cfg(any(target_os = "macos", windows))]
use std::fs;

#[cfg(any(target_os = "macos", windows))]
const IMPORT_CACHE: &[&str] = &[
    "ArtifactDB",
    "Artifacts",
    "SourceAssetDB",
    "DataStore",
    "PackageCache",
    "PackageManager",
    "ShaderCache",
];

pub(crate) fn clone_library(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (src, dst);
        bail!("warm caches require APFS on macOS or ReFS on Windows; use acquire --cold");
    }
    #[cfg(any(target_os = "macos", windows))]
    {
        use std::io::ErrorKind;
        #[cfg(windows)]
        let cluster_size = crate::windows::cluster_size(src, dst)?;
        #[cfg(windows)]
        let copy = |s: &Path, d: &Path| crate::windows::clone_file(s, d, cluster_size);
        #[cfg(target_os = "macos")]
        let copy = clone_macos_file;
        for name in IMPORT_CACHE {
            let path = src.join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => clone_entry(&path, &dst.join(name), &copy)
                    .with_context(|| format!("failed to clone Library/{name}"))?,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(
            fs::symlink_metadata(dst.join("ArtifactDB")).is_ok_and(|m| m.is_file()),
            "snapshot is missing ArtifactDB"
        );
        Ok(())
    }
}

#[cfg(any(target_os = "macos", windows))]
fn clone_entry(src: &Path, dst: &Path, copy: &impl Fn(&Path, &Path) -> Result<()>) -> Result<()> {
    let info = fs::symlink_metadata(src)?;
    #[cfg(windows)]
    ensure!(
        !crate::windows::is_reparse(&info),
        "refusing cache reparse point: {}",
        src.display()
    );
    if info.is_dir() && !info.is_symlink() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            let n = name.to_string_lossy();
            if matches!(
                n.as_ref(),
                "EditorInstance.json" | "ProtocolInstance.json" | "Pipeline" | "uds.lock"
            ) || n.ends_with(".pid")
                || n.ends_with("-lock")
            {
                continue;
            }
            clone_entry(&entry.path(), &dst.join(name), copy)?;
        }
    } else if info.is_file() && !info.is_symlink() {
        copy(src, dst)?;
    } else {
        bail!("refusing symlink or special cache entry: {}", src.display());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clone_macos_file(src: &Path, dst: &Path) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
    let from = CString::new(src.as_os_str().as_bytes())?;
    let to = CString::new(dst.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: u32 = 0x0001; // Darwin SDK: sys/clonefile.h
    // Both C strings remain alive throughout the call.
    if unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "native clone failed from {} to {} (same APFS volume required)",
                src.display(),
                dst.display()
            )
        });
    }
    Ok(())
}

/// Publish the completed cache atomically without replacing any destination.
pub(crate) fn install_library(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (src, dst);
        bail!("cache publishing is not supported on this platform");
    }
    #[cfg(windows)]
    return crate::windows::install_library(src, dst);
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
        let from = CString::new(src.as_os_str().as_bytes())?;
        let to = CString::new(dst.as_os_str().as_bytes())?;
        // The C strings outlive the call; RENAME_EXCL refuses an existing path.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}
