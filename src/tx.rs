use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const WAL_MAGIC: &[u8; 8] = b"SMKWAL\x04\x00";

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn is_smk_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        let comm = PathBuf::from(format!("/proc/{}/comm", pid));
        match fs::read_to_string(comm) {
            Ok(name) => name.trim().to_ascii_lowercase().contains("smk"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    }

    #[cfg(target_os = "macos")]
    {
        // macOS has no /proc. If ps cannot be queried, fail closed and keep
        // the lock rather than risk stealing it from a live process.
        match std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
        {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .to_ascii_lowercase()
                    .contains("smk")
            }
            Ok(out) if out.stdout.is_empty() => false,
            Ok(_) | Err(_) => true,
        }
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        match std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
        {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .to_ascii_lowercase()
                    .contains("smk")
            }
            Ok(out) if out.stdout.is_empty() => false,
            Ok(_) | Err(_) => true,
        }
    }

    #[cfg(windows)]
    {
        match std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
            .output()
        {
            Ok(out) => {
                let s = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                s.contains(&format!("\"{}\"", pid)) && s.contains("smk")
            }
            Err(_) => true,
        }
    }
}

pub struct RepoLock {
    path: PathBuf,
}

impl RepoLock {
    pub fn acquire(repo: &Path) -> io::Result<Self> {
        let lock_path = repo.join("repo.lock");
        for attempt in 0..60 {
            match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
                Ok(mut f) => {
                    let _ = write!(f, "{}:{}", std::process::id(), now_secs());
                    let _ = f.sync_all();
                    return Ok(Self { path: lock_path });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if let Ok(raw) = fs::read_to_string(&lock_path) {
                        let mut parts = raw.trim().split(':');
                        if let Some(pid_str) = parts.next() {
                            if let Ok(owner_pid) = pid_str.parse::<u32>() {
                                // Lock age is not proof of process death: a long-running
                                // operation must retain its lock for as long as it is alive.
                                if owner_pid != std::process::id() && !is_smk_pid_alive(owner_pid) {
                                    let _ = fs::remove_file(&lock_path);
                                    continue;
                                }
                            }
                        }
                    }
                    if attempt == 59 {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Repository is locked by an active smk process (repo.lock)",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct TxGuard<'a> {
    repo: &'a Path,
    committed: bool,
    _lock: RepoLock,
}

impl<'a> TxGuard<'a> {
    pub fn begin(repo: &'a Path) -> io::Result<Self> {
        let lock = RepoLock::acquire(repo)?;
        recover_if_dirty(repo)?;

        let pack_len = fs::metadata(repo.join("cas.pack")).map(|m| m.len()).unwrap_or(0);
        let meta_len = fs::metadata(repo.join("meta.tsv")).map(|m| m.len()).unwrap_or(0);
        let max_ver = crate::get_versions(repo).unwrap_or_default().into_iter().max().unwrap_or(0);
        let idx_bytes = fs::read(repo.join("cas.idx")).unwrap_or_default();
        let refs_bytes = fs::read(repo.join("refs.tsv")).unwrap_or_default();
        let fed_bytes = fs::read(repo.join("federation_state.tsv")).unwrap_or_default();
        let par_bytes = fs::read(repo.join("parents.tsv")).unwrap_or_default();

        let mut wal_buf = Vec::with_capacity(
            8 + 8 + 8 + 4 + 4 + idx_bytes.len() + 4 + refs_bytes.len() + 4 + fed_bytes.len() + 4 + par_bytes.len(),
        );
        wal_buf.extend_from_slice(WAL_MAGIC);
        wal_buf.extend_from_slice(&pack_len.to_le_bytes());
        wal_buf.extend_from_slice(&meta_len.to_le_bytes());
        wal_buf.extend_from_slice(&max_ver.to_le_bytes());
        wal_buf.extend_from_slice(&(idx_bytes.len() as u32).to_le_bytes());
        wal_buf.extend_from_slice(&idx_bytes);
        wal_buf.extend_from_slice(&(refs_bytes.len() as u32).to_le_bytes());
        wal_buf.extend_from_slice(&refs_bytes);
        wal_buf.extend_from_slice(&(fed_bytes.len() as u32).to_le_bytes());
        wal_buf.extend_from_slice(&fed_bytes);
        wal_buf.extend_from_slice(&(par_bytes.len() as u32).to_le_bytes());
        wal_buf.extend_from_slice(&par_bytes);

        let wal_tmp = repo.join("wal.log.tmp");
        let mut f = File::create(&wal_tmp)?;
        f.write_all(&wal_buf)?;
        f.sync_all()?;
        drop(f);
        atomic_replace(&wal_tmp, &repo.join("wal.log"))?;
        sync_dir(repo)?;

        Ok(Self { repo, committed: false, _lock: lock })
    }

    pub fn commit(mut self) -> io::Result<()> {
        let pack = OpenOptions::new().write(true).open(self.repo.join("cas.pack"))?;
        pack.sync_all()?;
        drop(pack);
        let wal = self.repo.join("wal.log");
        if wal.exists() {
            fs::remove_file(wal)?;
            sync_dir(self.repo)?;
        }
        self.committed = true;
        Ok(())
    }
}

impl<'a> Drop for TxGuard<'a> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = recover_if_dirty(self.repo);
        }
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let d = File::open(dir)?;
        d.sync_all()?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
        {
            Ok(d) => match d.sync_all() {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
                Err(e) => Err(e),
            },
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
            Err(e) => Err(e),
        }
    }
}

pub fn atomic_replace(tmp_path: &Path, target: &Path) -> io::Result<()> {
    // Canonicalize parent directories (including macOS /var -> /private/var)
    // and rebuild the final component to normalize trailing separators.
    fn normalized_file_path(path: &Path) -> io::Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Atomic-replace path has no file name")
        })?;
        let parent = path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        Ok(parent.join(name))
    }

    let source = normalized_file_path(tmp_path)?;
    let destination = normalized_file_path(target)?;
    if source.parent() != destination.parent() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Atomic replacement requires source and target in the same directory",
        ));
    }
    match fs::symlink_metadata(&destination) {
        Ok(meta) if meta.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot atomically replace a directory with a file",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    match fs::rename(&source, &destination) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn MoveFileExW(lpExistingFileName: *const u16, lpNewFileName: *const u16, dwFlags: u32) -> i32;
            }
            const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
            const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
            let src_w: Vec<u16> = source.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let dst_w: Vec<u16> = destination.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
            if ok != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
        #[cfg(not(windows))]
        Err(e) => Err(e),
    }
}

pub fn atomic_write(target: &Path, data: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Atomic-write target has no file name")
    })?;

    // create_new prevents concurrent writers from sharing or truncating a temp file.
    let (tmp_path, mut file) = loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let mut name = file_name.to_os_string();
        name.push(format!(".{}.{}.tmp", std::process::id(), id));
        let candidate = parent.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };

    let write_result = (|| {
        file.write_all(data)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = atomic_replace(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    sync_dir(parent)
}

pub fn recover_if_dirty(repo: &Path) -> io::Result<()> {
    let wal_path = repo.join("wal.log");
    if !wal_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(&wal_path)?;

    if bytes.len() == 8 {
        let safe_len = u64::from_le_bytes(bytes.try_into().unwrap());
        let pack_path = repo.join("cas.pack");
        if pack_path.exists() {
            let cur_len = fs::metadata(&pack_path)?.len();
            if cur_len > safe_len {
                let f = OpenOptions::new().write(true).open(&pack_path)?;
                f.set_len(safe_len)?;
                f.sync_all()?;
            }
        }
    } else if bytes.len() >= 32
        && (&bytes[0..8] == WAL_MAGIC || &bytes[0..8] == b"SMKWAL\x03\x00" || &bytes[0..8] == b"SMKWAL\x02\x00")
    {
        let is_v4 = &bytes[0..8] == WAL_MAGIC;
        let is_v3_plus = is_v4 || &bytes[0..8] == b"SMKWAL\x03\x00";
        let safe_pack_len = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let safe_meta_len = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let safe_max_ver = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let idx_len = u32::from_le_bytes(bytes[28..32].try_into().unwrap()) as usize;

        if 32 + idx_len + 4 <= bytes.len() {
            let idx_slice = &bytes[32..32 + idx_len];
            let refs_off = 32 + idx_len;
            let refs_len = u32::from_le_bytes(bytes[refs_off..refs_off + 4].try_into().unwrap()) as usize;
            if refs_off + 4 + refs_len <= bytes.len() {
                let refs_slice = &bytes[refs_off + 4..refs_off + 4 + refs_len];

                let pack_path = repo.join("cas.pack");
                if pack_path.exists() && fs::metadata(&pack_path)?.len() > safe_pack_len {
                    let f = OpenOptions::new().write(true).open(&pack_path)?;
                    f.set_len(safe_pack_len)?;
                    f.sync_all()?;
                }

                let meta_path = repo.join("meta.tsv");
if meta_path.exists() && fs::metadata(&meta_path)?.len() > safe_meta_len {
let f = OpenOptions::new().write(true).open(&meta_path)?;
f.set_len(safe_meta_len)?;
f.sync_all()?;
}
if let Ok(vers) = crate::get_versions(repo) {
for v in vers {
if v > safe_max_ver {
let _ = fs::remove_file(crate::mask_path(repo, v));
}
}
}
atomic_write(&repo.join("cas.idx"), idx_slice)?;
atomic_write(&repo.join("refs.tsv"), refs_slice)?;
if is_v3_plus {
let fed_off = refs_off + 4 + refs_len;
if fed_off + 4 <= bytes.len() {
let fed_len = u32::from_le_bytes(bytes[fed_off..fed_off + 4].try_into().unwrap()) as usize;
if fed_off + 4 + fed_len <= bytes.len() {
let fed_slice = &bytes[fed_off + 4..fed_off + 4 + fed_len];
atomic_write(&repo.join("federation_state.tsv"), fed_slice)?;
if is_v4 {
let par_off = fed_off + 4 + fed_len;
if par_off + 4 <= bytes.len() {
let par_len = u32::from_le_bytes(bytes[par_off..par_off + 4].try_into().unwrap()) as usize;
if par_off + 4 + par_len <= bytes.len() {
let par_slice = &bytes[par_off + 4..par_off + 4 + par_len];
atomic_write(&repo.join("parents.tsv"), par_slice)?;
}
}
}
}
}
}
eprintln!("[smk] WAL recovery: rolled back uncommitted transaction to v{}", safe_max_ver);
}
}
}
if let Ok(entries) = fs::read_dir(repo) {
for e in entries.flatten() {
if e.file_name().to_string_lossy().ends_with(".tmp") {
let _ = fs::remove_file(e.path());
}
}
}
fs::remove_file(&wal_path)?;
sync_dir(repo)?;
Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_dir() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("smk-atomic-replace-{}-{}", std::process::id(), stamp));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn atomic_replace_replaces_file_and_rejects_directory() {
        let dir = test_dir();
        let source = dir.join("source.tmp");
        let target = dir.join("target");
        fs::write(&source, b"new contents").unwrap();
        fs::write(&target, b"old contents").unwrap();

        atomic_replace(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new contents");
        assert!(!source.exists());

        let directory = dir.join("directory");
        fs::create_dir_all(&directory).unwrap();
        fs::write(&source, b"must not replace a directory").unwrap();
        let error = atomic_replace(&source, &directory).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(directory.is_dir());
        assert_eq!(fs::read(&source).unwrap(), b"must not replace a directory");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_replace_normalizes_trailing_separator() {
        let dir = test_dir();
        let source = dir.join("source.tmp");
        let target = dir.join("target");
        fs::write(&source, b"replacement").unwrap();
        fs::write(&target, b"original").unwrap();

        let target_with_separator = PathBuf::from(format!("{}/", target.display()));
        atomic_replace(&source, &target_with_separator).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"replacement");

        let _ = fs::remove_dir_all(dir);
    }
}
