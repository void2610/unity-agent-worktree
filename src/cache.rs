#[cfg(target_os = "macos")]
use anyhow::ensure;
use anyhow::{Result, bail};
#[cfg(target_os = "macos")]
use std::fs;
use std::path::Path;

/// Conservative allowlist. Never bring along a running editor's state or compiled code.
#[cfg(target_os = "macos")]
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
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (src, dst);
        bail!("warm Unity caches require macOS APFS; use acquire --cold on this platform");
    }
    #[cfg(target_os = "macos")]
    {
        use anyhow::Context;
        use std::io::ErrorKind;
        for name in IMPORT_CACHE {
            let path = src.join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => clone_entry(&path, &dst.join(name))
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

#[cfg(target_os = "macos")]
fn clone_entry(src: &Path, dst: &Path) -> Result<()> {
    use anyhow::Context;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let info = fs::symlink_metadata(src)?;
    if info.is_dir() {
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
            clone_entry(&entry.path(), &dst.join(name))?;
        }
    } else if info.is_file() {
        let from = CString::new(src.as_os_str().as_bytes())?;
        let to = CString::new(dst.as_os_str().as_bytes())?;
        // Darwin SDK: <sys/clonefile.h>. libc does not expose this flag.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        // Regular files only; no directory-wide clone or byte-copy fallback.
        // The two C strings remain alive throughout the call.
        if unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "native clone failed from {} to {} (same APFS volume required)",
                    src.display(),
                    dst.display()
                )
            });
        }
    } else {
        bail!("refusing symlink or special cache entry: {}", src.display());
    }
    Ok(())
}

/// Publish the completed cache atomically without replacing any destination.
pub(crate) fn install_library(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (src, dst);
        bail!("warm Unity caches require macOS APFS");
    }
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt as _};
        let from = CString::new(src.as_os_str().as_bytes())?;
        let to = CString::new(dst.as_os_str().as_bytes())?;
        // The C strings outlive the call. RENAME_EXCL refuses an existing path.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}
