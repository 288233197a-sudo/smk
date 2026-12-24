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
    #[cfg(unix)]
    {
        // /proc is Linux-specific; macOS does not expose it by default.
        // Use the portable ps interface to recognize active SMK processes.
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
        {
            if out.status.success() {
                let name = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                return name.contains("smk");
            }
        }
        false
    }
    #[cfg(windows)]
    {
        if let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            return s.contains(&format!("\"{}\"", pid)) && s.contains("smk");
        }
        false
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
                                let ts = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                                let expired = ts > 0 && now_secs().saturating_sub(ts) > 3600;
                                if owner_pid != std::process::id() && (!is_smk_pid_alive(owner_pid) || expired) {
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
    match fs::rename(tmp_path, target) {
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
            let src_w: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let dst_w: Vec<u16> = target.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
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
