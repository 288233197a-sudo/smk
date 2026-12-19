use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

pub struct TxGuard<'a> {
    _lock: RepoLock,
    repo: &'a Path,
    committed: bool,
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
        fs::rename(&wal_tmp, repo.join("wal.log"))?;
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

pub fn atomic_write(target: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp_os = target.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = std::path::PathBuf::from(tmp_os);

    let mut f = File::create(&tmp_path)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);

    if target.exists() {
        let _ = fs::remove_file(target);
    }
    fs::rename(&tmp_path, target)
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
    // Remove leftover temporary files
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

pub struct RepoLock {
    path: std::path::PathBuf,
}

impl RepoLock {
    pub fn acquire(repo: &Path) -> io::Result<Self> {
        let lock_path = repo.join("repo.lock");
        for attempt in 0..50 {
            match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(Self { path: lock_path });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if attempt == 49 {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Repository is locked by another running smk process (repo.lock)",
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



