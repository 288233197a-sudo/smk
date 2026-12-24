use crate::dag::{self, DAG_MAGIC};
use crate::refs::Refs;
use crate::smask::Smask;
use memmap2::Mmap;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

fn load_dag_root(repo: &Path, rev: &str) -> io::Result<(Mmap, HashMap<[u8; 32], crate::smask::CasEntry>, [u8; 32])> {
    let refs = Refs::load(repo)?;
    let version = refs.resolve(rev)?;
    let mask = Smask::from_file(&crate::mask_path(repo, version))?;
    let mmap = crate::map_pack(repo)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty CAS pack"))?;
    let entry = mask.dict.iter()
        .find(|(hash, _)| hash == &mask.target_sha256)
        .map(|(_, entry)| *entry)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Epoch descriptor missing from dictionary"))?;
    let descriptor = crate::read_cas_verified(&mmap, entry, &mask.target_sha256)?;
    if descriptor.len() != 40 || &descriptor[..8] != DAG_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "This command requires a directory/Merkle-DAG epoch"));
    }
    let mut root = [0u8; 32];
    root.copy_from_slice(&descriptor[8..40]);
    let index = crate::load_index(repo)?;
    Ok((mmap, index, root))
}

fn collect_files(
    mmap: &Mmap,
    index: &HashMap<[u8; 32], crate::smask::CasEntry>,
    tree_hash: &[u8; 32],
    prefix: &str,
    files: &mut BTreeMap<String, u64>,
) -> io::Result<()> {
    for entry in dag::parse_tree_node(mmap, index, tree_hash)? {
        let path = if prefix.is_empty() { entry.name.clone() } else { format!("{}/{}", prefix, entry.name) };
        crate::tree::sanitize_rel_path(&path)?;
        if entry.is_dir {
            collect_files(mmap, index, &entry.hash, &path, files)?;
        } else {
            files.insert(path, entry.size);
        }
    }
    Ok(())
}

struct CompareWriter<'a> {
    file: &'a mut File,
    equal: bool,
}
impl Write for CompareWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut pos = 0usize;
        let mut scratch = [0u8; 8192];
        while pos < buf.len() {
            let take = (buf.len() - pos).min(scratch.len());
            match self.file.read(&mut scratch[..take]) {
                Ok(0) => {
                    self.equal = false;
                    break;
                }
                Ok(n) => {
                    if scratch[..n] != buf[pos..pos + n] {
                        self.equal = false;
                    }
                    pos += n;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn file_matches_snapshot(
    mmap: &Mmap,
    index: &HashMap<[u8; 32], crate::smask::CasEntry>,
    root: &[u8; 32],
    rel: &str,
    path: &Path,
) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut cmp = CompareWriter { file: &mut file, equal: true };
    dag::read_virtual_file_from(mmap, index, root, rel, 0, None, &mut cmp)?;
    let mut extra = [0u8; 1];
    let has_extra = cmp.file.read(&mut extra)? != 0;
    Ok(cmp.equal && !has_extra)
}

fn scan_worktree(root: &Path, repo_abs: &Path, prefix: &str, files: &mut BTreeSet<String>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(root)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == ".smk" {
            continue;
        }
        let path = entry.path();
        if path == repo_abs || path.starts_with(repo_abs) {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let rel = if prefix.is_empty() { name } else { format!("{}/{}", prefix, name) };
            files.insert(rel);
            continue;
        }
        if meta.is_dir() {
            let next = if prefix.is_empty() { name.clone() } else { format!("{}/{}", prefix, name) };
            scan_worktree(&path, repo_abs, &next, files)?;
        } else if meta.is_file() {
            let rel = if prefix.is_empty() { name } else { format!("{}/{}", prefix, name) };
            files.insert(rel);
        }
    }
    Ok(())
}

pub fn status(repo: &Path, short: bool) -> io::Result<()> {
    let refs = Refs::load(repo)?;
    let staged = crate::staging::status_entries(repo)?;
    let staged_map: HashMap<String, bool> = staged.iter().cloned().collect();
    if !short {
        println!("On branch {}", refs.head);
    }
    let head = refs.branches.get(&refs.head).copied().unwrap_or(0);
    if head == 0 {
        if !short { println!("No commits yet"); }
        if !staged.is_empty() {
            if !short { println!("Changes to be committed:"); }
            for (path, is_file) in &staged {
                let code = if *is_file { "A " } else { "D " };
                if short { println!("{}{}", code, path); } else { println!("  staged: {}", path); }
            }
        }
        let cwd = std::env::current_dir()?.canonicalize()?;
        let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
        let mut work = BTreeSet::new();
        scan_worktree(&cwd, &repo_abs, "", &mut work)?;
        work.retain(|p| !staged_map.get(p).copied().unwrap_or(false));
        if !work.is_empty() {
            if !short { println!("Untracked files:"); }
            for p in work {
                if short { println!("?? {}", p); } else { println!("  {}", p); }
            }
        }
        return Ok(());
    }

    if !short { println!("HEAD -> v{}", head); }
    let (mmap, index, root_hash) = load_dag_root(repo, "HEAD")?;
    let mut tracked = BTreeMap::new();
    collect_files(&mmap, &index, &root_hash, "", &mut tracked)?;

    if !staged.is_empty() {
        if !short { println!("Changes to be committed:"); }
        for (path, is_file) in &staged {
            let code = match (*is_file, tracked.contains_key(path)) {
                (true, true) => "M ",
                (true, false) => "A ",
                (false, _) => "D ",
            };
            if short { println!("{}{}", code, path); } else { println!("  staged: {}{}", path, if code == "A " { " (new file)" } else if code == "D " { " (deleted)" } else { " (modified)" }); }
        }
    }

    let cwd = std::env::current_dir()?.canonicalize()?;
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut work = BTreeSet::new();
    scan_worktree(&cwd, &repo_abs, "", &mut work)?;

    let mut modified = Vec::new();
    let mut deleted = Vec::new();
    for (rel, _size) in &tracked {
        let path = cwd.join(rel);
        if let Some(is_staged_file) = staged_map.get(rel) {
            if *is_staged_file {
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        if !crate::staging::matches_working(repo, rel, &path)? { modified.push(rel.clone()); }
                    }
                    Ok(_) => modified.push(rel.clone()),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => deleted.push(rel.clone()),
                    Err(err) => return Err(err),
                }
            } else if path.exists() {
                modified.push(rel.clone());
            }
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                if !file_matches_snapshot(&mmap, &index, &root_hash, rel, &path)? {
                    modified.push(rel.clone());
                }
            }
            Ok(_) => modified.push(rel.clone()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => deleted.push(rel.clone()),
            Err(err) => return Err(err),
        }
    }
    let untracked: Vec<String> = work.into_iter().filter(|p| !tracked.contains_key(p) && !staged_map.get(p).copied().unwrap_or(false)).collect();

    if modified.is_empty() && deleted.is_empty() && untracked.is_empty() && staged.is_empty() {
        if !short { println!("nothing to commit, working tree clean"); }
        return Ok(());
    }
    if !modified.is_empty() {
        if !short { println!("Changes not staged for commit:"); }
        for p in modified { if short { println!(" M {}", p); } else { println!("  modified: {}", p); } }
    }
    if !deleted.is_empty() {
        if !short { println!("Changes not staged for commit:"); }
        for p in deleted { if short { println!(" D {}", p); } else { println!("  deleted: {}", p); } }
    }
    if !untracked.is_empty() {
        if !short { println!("Untracked files:"); }
        for p in untracked { if short { println!("?? {}", p); } else { println!("  {}", p); } }
    }
    Ok(())
}

pub fn switch(repo: &Path, branch: &str, create: bool) -> io::Result<()> {
    let mut refs = Refs::load(repo)?;
    if create {
        if refs.branches.contains_key(branch) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("Branch '{}' already exists", branch)));
        }
        let current = refs.branches.get(&refs.head).copied().unwrap_or(0);
        refs.branches.insert(branch.to_string(), current);
    } else if !refs.branches.contains_key(branch) {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("Branch '{}' not found; use -c to create it", branch)));
    }
    refs.head = branch.to_string();
    refs.save(repo)?;
    println!("Switched to {} branch '{}'", if create { "new" } else { "existing" }, branch);
    Ok(())
}

pub fn rev_parse(repo: &Path, rev: &str) -> io::Result<()> {
    let refs = Refs::load(repo)?;
    println!("v{}", refs.resolve(rev)?);
    Ok(())
}

pub fn show(repo: &Path, rev: &str) -> io::Result<()> {
    let refs = Refs::load(repo)?;
    let version = refs.resolve(rev)?;
    let mask = Smask::from_file(&crate::mask_path(repo, version))?;
    println!("commit v{}", version);
    let mut labels = Vec::new();
    for (name, value) in &refs.branches { if *value == version { labels.push(format!("branch: {}", name)); } }
    for (name, value) in &refs.tags { if *value == version { labels.push(format!("tag: {}", name)); } }
    if !labels.is_empty() { println!("Refs: {}", labels.join(", ")); }
    if let Ok(raw) = fs::read_to_string(repo.join("meta.tsv")) {
        for line in raw.lines() {
            let parts: Vec<&str> = line.splitn(8, '\t').collect();
            if parts.len() >= 4 && parts[0].parse::<u32>().ok() == Some(version) {
                println!("Date: {}", parts[1]);
                println!("Branch: {}", parts[2]);
                println!("    {}", parts[3]);
                if parts.len() >= 8 {
                    println!("Logical bytes: {}", parts[4]);
                    println!("PATCHes: {} ({} bytes)", parts[5], parts[6]);
                    println!("New CAS bytes: {}", parts[7]);
                }
                break;
            }
        }
    }
    println!("Dictionary entries: {}", mask.dict.len());
    println!("Instructions: {}", mask.instructions.len());
    println!("Base epoch: v{}", mask.base_epoch_id);
    Ok(())
}

pub fn ls_tree(repo: &Path, rev: &str, recursive: bool) -> io::Result<()> {
    let (mmap, index, root_hash) = load_dag_root(repo, rev)?;
    if recursive {
        let mut files = BTreeMap::new();
        collect_files(&mmap, &index, &root_hash, "", &mut files)?;
        for (path, size) in files { println!("blob {}\t{} bytes", path, size); }
    } else {
        for entry in dag::parse_tree_node(&mmap, &index, &root_hash)? {
            println!("{} {}\t{}\t{} bytes",
                if entry.is_dir { "tree" } else { "blob" },
                entry.hash.iter().take(6).map(|b| format!("{:02x}",b)).collect::<String>(),
                entry.name, entry.size);
        }
    }
    Ok(())
}

pub fn cat_file(repo: &Path, rev: &str, path: &str, offset: u64, len: Option<u64>) -> io::Result<()> {
    let (mmap, index, root_hash) = load_dag_root(repo, rev)?;
    dag::read_virtual_file_from(&mmap, &index, &root_hash, path, offset, len, &mut io::stdout().lock())?;
    Ok(())
}
