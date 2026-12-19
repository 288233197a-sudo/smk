use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

pub const TREE_MAGIC: &[u8; 8] = b"SMKTREE\x01";

// Рекурсивно стримит каталог в любой Write (например, в пайп для FastCDC)
pub fn stream_dir<W: Write>(root: &Path, out: &mut W) -> io::Result<()> {
    out.write_all(TREE_MAGIC)?;
    write_dir_recursive(root, root, out)?;
    out.write_all(&0u16.to_le_bytes())?; // Маркер конца потока
    out.flush()
}

fn write_dir_recursive<W: Write>(root: &Path, current: &Path, out: &mut W) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(current)?.filter_map(Result::ok).collect();
    // Сортируем по имени для 100% детерминированной дедупликации в FastCDC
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

            out.write_all(&(path_bytes.len() as u16).to_le_bytes())?;
            out.write_all(path_bytes)?;
            out.write_all(&meta.len().to_le_bytes())?;

            let mut f = File::open(&path)?;
            io::copy(&mut f, out)?;
        }
    }
    Ok(())
}

// Распаковывает поток SMKTREE обратно в каталог на диске
pub fn unpack_tree<R: Read>(reader: &mut R, target_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(target_dir)?;
    let mut len_buf = [0u8; 2];

    loop {
        reader.read_exact(&mut len_buf)?;
        let path_len = u16::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break; // Конец архива
        }
        let mut path_bytes = vec![0u8; path_len];
        reader.read_exact(&mut path_bytes)?;
        let rel_path = String::from_utf8_lossy(&path_bytes);

        let mut size_buf = [0u8; 8];
        reader.read_exact(&mut size_buf)?;
        let file_size = u64::from_le_bytes(size_buf);

        let full_path = target_dir.join(rel_path.as_ref());
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out_file = File::create(&full_path)?;
        let mut limited = reader.take(file_size);
        io::copy(&mut limited, &mut out_file)?;
    }
    Ok(())
}
