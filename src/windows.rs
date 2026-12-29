//! Native ReFS cloning; a failed aligned clone is never replaced by a byte copy.
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::windows::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, OpenOptionsExt as _},
        io::AsRawHandle as _,
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SPARSE_FILE, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetDiskFreeSpaceW,
        GetVolumeInformationByHandleW, GetVolumePathNameW,
    },
    System::{
        IO::DeviceIoControl,
        Ioctl::{DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_SET_SPARSE},
        Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

pub(crate) fn is_reparse(m: &fs::Metadata) -> bool {
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn volume(p: &Path) -> Result<(u32, String)> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)?;
    let mut serial = 0;
    let mut name = [0_u16; 64];
    // The directory handle and writable buffers remain live throughout the call.
    if unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle(),
            null_mut(),
            0,
            &mut serial,
            null_mut(),
            null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("query Windows volume");
    }
    let n = name.iter().position(|&u| u == 0).unwrap_or(name.len());
    Ok((serial, String::from_utf16(&name[..n])?))
}

pub(crate) fn cluster_size(source: &Path, dest: &Path) -> Result<u64> {
    let (id, fs) = volume(source)?;
    let (target_id, target_fs) = volume(dest)?;
    ensure!(
        fs.eq_ignore_ascii_case("refs") && target_fs.eq_ignore_ascii_case("refs"),
        "warm Windows caches require ReFS (source: {fs}, destination: {target_fs}); use acquire --cold on NTFS"
    );
    ensure!(id == target_id, "clone paths are on different ReFS volumes");
    let mut src: Vec<_> = source.as_os_str().encode_wide().collect();
    ensure!(!src.contains(&0), "invalid Windows path");
    src.push(0);
    let mut root = vec![0_u16; 32768];
    let (mut sectors, mut bytes) = (0, 0);
    // Strings are UTF-16 and NUL-terminated; outputs have the documented sizes.
    unsafe {
        if GetVolumePathNameW(src.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
            return Err(io::Error::last_os_error()).context("resolve ReFS volume root");
        }
        if GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors,
            &mut bytes,
            null_mut(),
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("read ReFS allocation unit");
        }
    }
    let cluster = u64::from(sectors) * u64::from(bytes);
    ensure!(
        (512..=1024 * 1024).contains(&cluster) && cluster.is_power_of_two(),
        "invalid allocation unit"
    );
    Ok(cluster)
}

fn ioctl(file: &File, action: u32, buffer: *const std::ffi::c_void, len: u32) -> io::Result<()> {
    let mut returned = 0;
    // This is synchronous; the caller's input is live and these requests have no output payload.
    let code = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            action,
            buffer,
            len,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if code == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn clone_file(src: &Path, dst: &Path, cluster: u64) -> Result<()> {
    let mut input = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(src)?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && !is_reparse(&meta),
        "not a regular source file"
    );
    let output = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .create_new(true)
        .open(dst)?;
    if meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
        ioctl(&output, FSCTL_SET_SPARSE, null(), 0).context("preserve sparse target")?;
    }
    let len = meta.len();
    ensure!(len <= i64::MAX as u64, "file too large");
    output.set_len(len)?;
    let aligned = len / cluster * cluster;
    let mut offset = 0;
    while offset < aligned {
        // Each operation is cluster-aligned and strictly smaller than 4 GiB.
        let bytes = (aligned - offset).min(1 << 30);
        let data = DUPLICATE_EXTENTS_DATA {
            FileHandle: input.as_raw_handle(),
            SourceFileOffset: offset as i64,
            TargetFileOffset: offset as i64,
            ByteCount: bytes as i64,
        };
        ioctl(&output, FSCTL_DUPLICATE_EXTENTS_TO_FILE, (&data as *const DUPLICATE_EXTENTS_DATA).cast(),
            size_of::<DUPLICATE_EXTENTS_DATA>() as u32).with_context(|| format!(
                "ReFS refused {} at offset {offset}; check the volume, integrity streams and clone limits", src.display()))?;
        offset += bytes;
    }
    // ReFS cannot clone a fractional allocation unit: only this final fragment is byte-copied.
    if len > aligned {
        input.seek(SeekFrom::Start(aligned))?;
        let mut out = &output;
        out.seek(SeekFrom::Start(aligned))?;
        let tail = len - aligned;
        ensure!(
            io::copy(&mut input.take(tail), &mut out)? == tail,
            "short cache read"
        );
    }
    let mut times = fs::FileTimes::new();
    if let Ok(t) = meta.modified() {
        times = times.set_modified(t);
    }
    if let Ok(t) = meta.accessed() {
        times = times.set_accessed(t);
    }
    output.set_times(times)?;
    Ok(())
}

pub(crate) fn pid_gone(pid: i32) -> Result<bool> {
    // This handle can query process state, not modify it.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    if h.is_null() {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(true);
        }
        return Err(e).context("cannot check Unity PID");
    }
    let mut code = 0;
    let ok = unsafe { GetExitCodeProcess(h, &mut code) };
    let error = io::Error::last_os_error();
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return Err(error).context("cannot read Unity editor state");
    }
    Ok(code != STILL_ACTIVE as u32)
}

pub(crate) fn probe_idle_file(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .with_context(|| format!("Unity marker is open or inaccessible: {}", path.display()))?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && !is_reparse(&m),
        "unexpected Unity marker type"
    );
    Ok(f)
}

pub(crate) fn install_library(src: &Path, dst: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    // Prefix long paths using native canonical names, while retaining a fresh destination leaf.
    let source = fs::canonicalize(src)?;
    let target = fs::canonicalize(dst.parent().context("destination has no parent")?)?
        .join(dst.file_name().context("destination has no basename")?);
    let source: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    // No overwrite or copy-across-volume flags.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error()).context("publish cloned Library");
    }
    Ok(())
}
