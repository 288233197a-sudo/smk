use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

pub const TREE_MAGIC: &[u8; 8] = b"SMKTREE\x01";

pub fn sanitize_rel_path(raw: &str) -> io::Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Empty or null-containing path in tree"));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Absolute path forbidden in tree"));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Path traversal blocked in tree entry: '{}'", raw),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid root path in tree"));
    }
    Ok(clean)
}

pub fn stream_dir<W: Write>(root: &Path, out: &mut W) -> io::Result<()> {
    out.write_all(TREE_MAGIC)?;
    write_dir_recursive(root, root, out)?;
    out.write_all(&0u16.to_le_bytes())?;
    out.flush()
}

fn write_dir_recursive<W: Write>(root: &Path, current: &Path, out: &mut W) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(current)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".smk" || name_str == ".git" || name_str == "target" {
            continue;
        }
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            write_dir_recursive(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let path_bytes = rel_str.as_bytes();
            if path_bytes.len() > u16::MAX as usize {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Path length exceeds 65535 bytes"));
            }

            out.write_all(&(path_bytes.len() as u16).to_le_bytes())?;
            out.write_all(path_bytes)?;
            out.write_all(&meta.len().to_le_bytes())?;

            let mut f = File::open(&path)?;
            io::copy(&mut f, out)?;
        }
    }
    Ok(())
}

pub fn unpack_tree<R: Read>(reader: &mut R, target_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(target_dir)?;
    let mut len_buf = [0u8; 2];

    loop {
        reader.read_exact(&mut len_buf)?;
        let path_len = u16::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break;
        }
        let mut path_bytes = vec![0u8; path_len];
        reader.read_exact(&mut path_bytes)?;
        let rel_raw = String::from_utf8(path_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 path in tree"))?;
        let safe_rel = sanitize_rel_path(&rel_raw)?;

        let mut size_buf = [0u8; 8];
        reader.read_exact(&mut size_buf)?;
        let file_size = u64::from_le_bytes(size_buf);

        let full_path = target_dir.join(safe_rel);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out_file = File::create(&full_path)?;
        let mut limited = reader.take(file_size);
        let copied = io::copy(&mut limited, &mut out_file)?;
        if copied != file_size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Truncated file data in tree stream"));
        }
    }
    Ok(())
}
