use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn is_smk_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let comm = PathBuf::from(format!("/proc/{}/comm", pid));
        if let Ok(name) = fs::read_to_string(comm) {
            return name.trim().contains("smk");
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
        for attempt in 0..40 {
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
                    if attempt == 39 {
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
        let wal_tmp = repo.join("wal.log.tmp");
        let mut f = File::create(&wal_tmp)?;
        f.write_all(&pack_len.to_le_bytes())?;
        f.sync_all()?;
        drop(f);
        atomic_replace(&wal_tmp, &repo.join("wal.log"))?;
        Ok(Self { repo, committed: false, _lock: lock })
    }

    pub fn commit(mut self) -> io::Result<()> {
        let pack = OpenOptions::new().write(true).open(self.repo.join("cas.pack"))?;
        pack.sync_all()?;
        drop(pack);
        let wal = self.repo.join("wal.log");
        if wal.exists() {
            fs::remove_file(wal)?;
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

fn atomic_replace(tmp_path: &Path, target: &Path) -> io::Result<()> {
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
    let mut tmp_os = target.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.tmp", std::process::id()));
    let tmp_path = PathBuf::from(tmp_os);

    let mut f = File::create(&tmp_path)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);

    atomic_replace(&tmp_path, target)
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
                eprintln!(
                    "[smk] WAL recovery: truncated {} uncommitted trailing bytes from cas.pack",
                    cur_len - safe_len
                );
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
    Ok(())
}
