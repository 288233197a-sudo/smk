use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
struct Entry {
    path: String,
    object: Option<String>,
}

fn index_path(repo: &Path) -> PathBuf {
    repo.join("index.tsv")
}

fn objects_dir(repo: &Path) -> PathBuf {
    repo.join("index-objects")
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes { out.push_str(&format!("{:02x}", b)); }
    out
}

fn decode_hex(s: &str) -> io::Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid staged path encoding"));
    }
    (0..s.len()).step_by(2).map(|i| {
        u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid staged path encoding"))
    }).collect()
}

fn load(repo: &Path) -> io::Result<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    let path = index_path(repo);
    if !path.exists() { return Ok(entries); }
    for line in fs::read_to_string(path)?.lines() {
        let mut parts = line.split('\t');
        let encoded = parts.next().unwrap_or("");
        let object = parts.next().unwrap_or("");
        if parts.next().is_some() { continue; }
        let rel = String::from_utf8(decode_hex(encoded)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Staged path is not UTF-8"))?;
        let object = if object == "-" { None } else if object.len() == 64 { Some(object.to_string()) } else { continue };
        entries.insert(rel.clone(), Entry { path: rel, object });
    }
    Ok(entries)
}

fn save(repo: &Path, entries: &BTreeMap<String, Entry>) -> io::Result<()> {
    let mut out = String::new();
    for entry in entries.values() {
        out.push_str(&encode_hex(entry.path.as_bytes()));
        out.push('\t');
        out.push_str(entry.object.as_deref().unwrap_or("-"));
        out.push('\n');
    }
    crate::tx::atomic_write(&index_path(repo), out.as_bytes())
}

fn prune_objects(repo: &Path, entries: &BTreeMap<String, Entry>) -> io::Result<()> {
    let live: std::collections::HashSet<&str> = entries.values()
        .filter_map(|entry| entry.object.as_deref())
        .collect();
    let dir = objects_dir(repo);
    if !dir.exists() { return Ok(()); }
    for item in fs::read_dir(&dir)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".tmp") || name.starts_with(".stage-") { continue; }
        if !live.contains(name.as_ref()) && item.file_type()?.is_file() {
            fs::remove_file(item.path())?;
        }
    }
    Ok(())
}

fn normalize_path(path: &Path, cwd: &Path) -> io::Result<String> {
    let rel = if path.is_absolute() {
        if path.components().any(|component| component == Component::ParentDir) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Staged paths cannot contain '..'"));
        }
        // Canonicalize the parent, not the leaf: this resolves aliases such as
        // macOS /var -> /private/var while preserving a final symlink as a leaf.
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "A file or directory path is required")
        })?;
        let parent = path.parent().unwrap_or_else(|| Path::new(".")).canonicalize()?;
        let absolute = parent.join(name);
        absolute
            .strip_prefix(cwd)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Path must be inside the current working directory"))?
            .to_path_buf()
    } else {
        path.to_path_buf()
    };
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(p) => parts.push(p.to_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Non-UTF-8 paths are not supported by the staging index"))?.to_string()),
            Component::CurDir => {}
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "Staged paths cannot contain '..' or absolute prefixes")),
        }
    }
    if parts.is_empty() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "A file or directory path is required")); }
    if parts.first().map(|p| p == ".smk" || p == ".git").unwrap_or(false) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Repository metadata directories cannot be staged"));
    }
    let normalized = parts.join("/");
    if normalized.contains(['\t', '\n', '\r']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Paths containing tabs or newlines are not supported"));
    }
    Ok(normalized)
}

fn store_object(repo: &Path, rel: &str, bytes: &[u8]) -> io::Result<Entry> {
    let hash = encode_hex(&Sha256::digest(bytes));
    fs::create_dir_all(objects_dir(repo))?;
    let object_path = objects_dir(repo).join(&hash);
    if !object_path.exists() {
        let tmp = object_path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        crate::tx::atomic_replace(&tmp, &object_path)?;
    }
    Ok(Entry { path: rel.to_string(), object: Some(hash) })
}

fn store_file(repo: &Path, rel: &str, source: &Path) -> io::Result<Entry> {
    fs::create_dir_all(objects_dir(repo))?;
    let mut input = File::open(source)?;
    let temp = objects_dir(repo).join(format!(".stage-{}-{}.tmp", std::process::id(), rel.len()));
    let mut output = File::create(&temp)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    output.sync_all()?;
    drop(output);
    let hash = encode_hex(&hasher.finalize());
    let object = objects_dir(repo).join(&hash);
    if object.exists() {
        fs::remove_file(&temp)?;
    } else {
        crate::tx::atomic_replace(&temp, &object)?;
    }
    Ok(Entry { path: rel.to_string(), object: Some(hash) })
}

fn copy_verified_object(repo: &Path, hash: &str, target: &Path) -> io::Result<()> {
    let source = objects_dir(repo).join(hash);
    let mut input = File::open(source)?;
    if let Some(parent) = target.parent() { fs::create_dir_all(parent)?; }
    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let temp = target.with_file_name(format!(".{}.smk-{}-tmp", file_name, std::process::id()));
    let mut output = File::create(&temp)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    output.sync_all()?;
    drop(output);
    if encode_hex(&hasher.finalize()) != hash {
        let _ = fs::remove_file(&temp);
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Staged object hash mismatch"));
    }
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.is_dir() {
            let _ = fs::remove_file(&temp);
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Cannot replace a directory with a staged file"));
        }
    }
    crate::tx::atomic_replace(&temp, target)
}

fn read_head_file(repo: &Path, head: u32, rel: &str) -> io::Result<Vec<u8>> {
    let mut descriptor = Vec::new();
    crate::stream_to_writer(repo, head, &mut descriptor)?;
    if descriptor.len() != 40 || &descriptor[..8] != crate::dag::DAG_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "File restore requires a Merkle DAG snapshot"));
    }
    let mut root_hash = [0u8; 32];
    root_hash.copy_from_slice(&descriptor[8..40]);
    let mut bytes = Vec::new();
    crate::dag::read_virtual_file(repo, &root_hash, rel, 0, None, &mut bytes)?;
    Ok(bytes)
}

fn stage_file(repo: &Path, cwd: &Path, path: &Path, entries: &mut BTreeMap<String, Entry>) -> io::Result<()> {
    let rel = normalize_path(path, cwd)?;
    let full = cwd.join(path);
    let meta = fs::symlink_metadata(&full)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("Symbolic links are not supported by the staging index: {}", rel)));
    }
    if meta.is_dir() {
        let mut children: Vec<_> = fs::read_dir(&full)?.collect::<Result<_, _>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let name = child.file_name().to_string_lossy().into_owned();
            if name == ".smk" || name == ".git" { continue; }
            stage_file(repo, cwd, &path.join(child.file_name()), entries)?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("Not a regular file: {}", rel)));
    }
    entries.insert(rel.clone(), store_file(repo, &rel, &full)?);
    Ok(())
}

pub fn add(repo: &Path, paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "smk add requires at least one path")); }
    let cwd = std::env::current_dir()?.canonicalize()?;
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut entries = load(&repo_abs)?;
    for path in paths {
        let rel = normalize_path(path, &cwd)?;
        if cwd.join(path).exists() {
            stage_file(&repo_abs, &cwd, path, &mut entries)?;
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("Path does not exist: {}", rel)));
        }
    }
    save(&repo_abs, &entries)?;
    prune_objects(&repo_abs, &entries)
}

fn stage_delete_path(cwd: &Path, path: &Path, entries: &mut BTreeMap<String, Entry>) -> io::Result<()> {
    let rel = normalize_path(path, cwd)?;
    let full = cwd.join(path);
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() => {
            let mut children: Vec<_> = fs::read_dir(&full)?.collect::<Result<_, _>>()?;
            children.sort_by_key(|e| e.file_name());
            for child in children {
                let name = child.file_name().to_string_lossy().into_owned();
                if name == ".smk" || name == ".git" { continue; }
                stage_delete_path(cwd, &path.join(child.file_name()), entries)?;
            }
            fs::remove_dir(&full)?;
        }
        Ok(_) => {
            entries.insert(rel.clone(), Entry { path: rel, object: None });
            fs::remove_file(&full)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            entries.insert(rel.clone(), Entry { path: rel, object: None });
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

pub fn remove(repo: &Path, paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "smk rm requires at least one path")); }
    let cwd = std::env::current_dir()?;
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut entries = load(&repo_abs)?;
    for path in paths {
        stage_delete_path(&cwd, path, &mut entries)?;
    }
    save(&repo_abs, &entries)?;
    prune_objects(&repo_abs, &entries)
}

pub fn reset(repo: &Path, paths: &[PathBuf]) -> io::Result<()> {
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut entries = load(&repo_abs)?;
    if paths.is_empty() {
        entries.clear();
    } else {
        let cwd = std::env::current_dir()?;
        for path in paths {
            let rel = normalize_path(path, &cwd)?;
            entries.remove(&rel);
        }
    }
    save(&repo_abs, &entries)?;
    prune_objects(&repo_abs, &entries)
}

fn apply_staged(repo: &Path, root: &Path, entries: &BTreeMap<String, Entry>) -> io::Result<()> {
    for entry in entries.values() {
        let rel = Path::new(&entry.path);
        let target = root.join(rel);
        if !target.starts_with(root) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Staged path escapes the checkout root"));
        }
        match &entry.object {
            Some(hash) => {
                copy_verified_object(repo, hash, &target)
                    .map_err(|e| io::Error::new(e.kind(), format!("{}: {}", entry.path, e)))?;
            }
            None => {
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(())
}

pub fn commit(repo: &Path, message: &str) -> io::Result<u32> {
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let entries = load(&repo_abs)?;
    if entries.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Nothing staged; use 'smk add' first"));
    }
    let refs = crate::refs::Refs::load(&repo_abs)?;
    let base = refs.branches.get(&refs.head).copied().unwrap_or(0);
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let root = std::env::temp_dir().join(format!("smk-stage-{}-{}", std::process::id(), stamp));
    fs::create_dir_all(&root)?;
    let result = (|| -> io::Result<u32> {
        if base > 0 {
            let mut descriptor = Vec::new();
            crate::stream_to_writer(&repo_abs, base, &mut descriptor)?;
            if descriptor.len() != 40 || &descriptor[..8] != crate::dag::DAG_MAGIC {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Staged commits currently require a Merkle DAG base snapshot"));
            }
            let mut root_hash = [0u8; 32];
            root_hash.copy_from_slice(&descriptor[8..40]);
            crate::dag::checkout_dag(&repo_abs, &root_hash, &root)?;
        }
        apply_staged(&repo_abs, &root, &entries)?;
        crate::dag::ingest_dir_dag(&repo_abs, &root, None, message)
    })();
    let _ = fs::remove_dir_all(&root);
    let version = result?;
    crate::tx::atomic_write(&index_path(&repo_abs), b"")?;
    let _ = fs::remove_dir_all(objects_dir(&repo_abs));
    eprintln!("[smk] committed staged snapshot v{} ({} paths)", version, entries.len());
    Ok(version)
}


pub fn status_entries(repo: &Path) -> io::Result<Vec<(String, bool)>> {
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    Ok(load(&repo_abs)?.values().map(|e| (e.path.clone(), e.object.is_some())).collect())
}

pub fn matches_working(repo: &Path, rel: &str, working: &Path) -> io::Result<bool> {
    use std::io::Read;
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let entries = load(&repo_abs)?;
    let entry = match entries.get(rel) {
        Some(e) => e,
        None => return Ok(false),
    };
    let hash = match &entry.object {
        Some(h) => h,
        None => return Ok(false),
    };
    let staged = File::open(objects_dir(&repo_abs).join(hash))?;
    let mut current = File::open(working)?;
    if staged.metadata()?.len() != current.metadata()?.len() {
        return Ok(false);
    }
    let mut a = io::BufReader::new(staged);
    let mut b = io::BufReader::new(current);
    let mut ba = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
    loop {
        let na = a.read(&mut ba)?;
        let nb = b.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 { return Ok(true); }
    }
}


pub fn restore(repo: &Path, paths: &[PathBuf], staged: bool) -> io::Result<()> {
    if paths.is_empty() { return Err(io::Error::new(io::ErrorKind::InvalidInput, "smk restore requires at least one path")); }
    let cwd = std::env::current_dir()?;
    let repo_abs = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let mut entries = load(&repo_abs)?;
    let refs = crate::refs::Refs::load(&repo_abs)?;
    let head = refs.branches.get(&refs.head).copied().unwrap_or(0);

    for path in paths {
        let rel = normalize_path(path, &cwd)?;
        let target = cwd.join(path);
        if staged {
            if head == 0 {
                entries.remove(&rel);
            } else {
                match read_head_file(&repo_abs, head, &rel) {
                    Ok(bytes) => { entries.insert(rel.clone(), store_object(&repo_abs, &rel, &bytes)?); }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => { entries.remove(&rel); }
                    Err(e) => return Err(e),
                }
            }
        } else {
            match entries.get(&rel).map(|entry| entry.object.clone()) {
                Some(Some(hash)) => {
                    copy_verified_object(&repo_abs, &hash, &target)?;
                }
                Some(None) => match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                },
                None if head > 0 => {
                    let data = read_head_file(&repo_abs, head, &rel)?;
                    if let Some(parent) = target.parent() { fs::create_dir_all(parent)?; }
                    crate::tx::atomic_write(&target, &data)?;
                }
                None => return Err(io::Error::new(io::ErrorKind::NotFound, format!("No staged or HEAD version for {}", rel))),
            }
        }
    }
    if staged { save(&repo_abs, &entries)?; }
    Ok(())
}


#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::normalize_path;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(target_os = "macos")]
    #[test]
    fn absolute_paths_through_var_alias_match_canonical_working_directory() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("smk-path-alias-{}-{}", std::process::id(), stamp));
        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let file = project.join("file.txt");
        fs::write(&file, b"path alias").unwrap();

        let cwd = project.canonicalize().unwrap();
        let canonical_file = file.canonicalize().unwrap();
        let alias_file = if let Ok(relative) = canonical_file.strip_prefix("/private/var") {
            Path::new("/var").join(relative)
        } else {
            canonical_file
        };

        assert_eq!(normalize_path(&alias_file, &cwd).unwrap(), "file.txt");
        let _ = fs::remove_dir_all(root);
    }
}
