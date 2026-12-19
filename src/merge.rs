use crate::tree::{sanitize_rel_path, TREE_MAGIC};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Clone)]
struct DiskEntry {
    path: String,
    offset: u64,
    len: u64,
}

fn spool_and_external_sort<R: Read>(reader: &mut R, prefix: &str) -> io::Result<(PathBuf, PathBuf)> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let base_dir = std::env::temp_dir().join(format!("smk_ext_merge_{}_{}_{}", prefix, std::process::id(), ts));
    fs::create_dir_all(&base_dir)?;

    let data_path = base_dir.join("payload.bin");
    let mut data_w = BufWriter::with_capacity(64 * 1024, File::create(&data_path)?);
    let mut offset = 0u64;
    let mut len_buf = [0u8; 2];

    // Читаем поток на диск и нарезаем отсортированные run-файлы по 1024 записи (O(1) RAM)
    const RUN_LIMIT: usize = 1024;
    let mut chunk: Vec<DiskEntry> = Vec::with_capacity(RUN_LIMIT);
    let mut run_files: Vec<PathBuf> = Vec::new();

    let flush_run = |entries: &mut Vec<DiskEntry>, runs: &mut Vec<PathBuf>, dir: &Path| -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let rp = dir.join(format!("run_{}.tsv", runs.len()));
        let mut rw = BufWriter::new(File::create(&rp)?);
        for e in entries.iter() {
            writeln!(rw, "{}\t{}\t{}", e.path, e.offset, e.len)?;
        }
        rw.flush()?;
        entries.clear();
        runs.push(rp);
        Ok(())
    };

    loop {
        reader.read_exact(&mut len_buf)?;
        let path_len = u16::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break;
        }
        let mut p_bytes = vec![0u8; path_len];
        reader.read_exact(&mut p_bytes)?;
        let raw_path = String::from_utf8(p_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 path during merge"))?;
        let clean_path = sanitize_rel_path(&raw_path)?.to_string_lossy().replace('\\', "/");

        let mut size_buf = [0u8; 8];
        reader.read_exact(&mut size_buf)?;
        let size = u64::from_le_bytes(size_buf);

        let mut limited = reader.take(size);
        let copied = io::copy(&mut limited, &mut data_w)?;
        if copied != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Unexpected EOF while spooling merge tree"));
        }

        chunk.push(DiskEntry { path: clean_path, offset, len: size });
        offset += size;
        if chunk.len() >= RUN_LIMIT {
            flush_run(&mut chunk, &mut run_files, &base_dir)?;
        }
    }
    data_w.flush()?;
    flush_run(&mut chunk, &mut run_files, &base_dir)?;

    // K-way внешнее слияние run-файлов в единый отсортированный индекс на диске
    let sorted_idx_path = base_dir.join("sorted.tsv");
    let mut out_idx = BufWriter::new(File::create(&sorted_idx_path)?);
    let mut readers: Vec<BufReader<File>> = Vec::with_capacity(run_files.len());
    let mut heads: Vec<Option<DiskEntry>> = Vec::with_capacity(run_files.len());

    let read_next_entry = |r: &mut BufReader<File>| -> io::Result<Option<DiskEntry>> {
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line)? == 0 {
                return Ok(None);
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split('\t');
            if let (Some(p), Some(o), Some(l)) = (parts.next(), parts.next(), parts.next()) {
                return Ok(Some(DiskEntry {
                    path: p.to_string(),
                    offset: o.parse().unwrap_or(0),
                    len: l.parse().unwrap_or(0),
                }));
            }
        }
    };

    for rp in &run_files {
        let mut br = BufReader::new(File::open(rp)?);
        let first = read_next_entry(&mut br)?;
        readers.push(br);
        heads.push(first);
    }

    loop {
        let mut min_idx: Option<usize> = None;
        for (i, h) in heads.iter().enumerate() {
            if let Some(entry) = h {
                match min_idx {
                    None => min_idx = Some(i),
                    Some(mi) => {
                        if entry.path < heads[mi].as_ref().unwrap().path {
                            min_idx = Some(i);
                        }
                    }
                }
            }
        }
        match min_idx {
            None => break,
            Some(i) => {
                let e = heads[i].take().unwrap();
                writeln!(out_idx, "{}\t{}\t{}", e.path, e.offset, e.len)?;
                heads[i] = read_next_entry(&mut readers[i])?;
            }
        }
    }
    out_idx.flush()?;
    Ok((base_dir, sorted_idx_path))
}

struct SortedCursor {
    reader: BufReader<File>,
    current: Option<DiskEntry>,
}

impl SortedCursor {
    fn open(path: &Path) -> io::Result<Self> {
        let mut c = Self {
            reader: BufReader::new(File::open(path)?),
            current: None,
        };
        c.advance()?;
        Ok(c)
    }

    fn advance(&mut self) -> io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line)? == 0 {
                self.current = None;
                return Ok(());
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split('\t');
            if let (Some(p), Some(o), Some(l)) = (parts.next(), parts.next(), parts.next()) {
                self.current = Some(DiskEntry {
                    path: p.to_string(),
                    offset: o.parse().unwrap_or(0),
                    len: l.parse().unwrap_or(0),
                });
                return Ok(());
            }
        }
    }
}

fn files_equal(f1: &mut File, off1: u64, f2: &mut File, off2: u64, len: u64) -> io::Result<bool> {
    f1.seek(SeekFrom::Start(off1))?;
    f2.seek(SeekFrom::Start(off2))?;
    let mut b1 = [0u8; 32 * 1024];
    let mut b2 = [0u8; 32 * 1024];
    let mut rem = len;
    while rem > 0 {
        let to_read = (rem as usize).min(b1.len());
        f1.read_exact(&mut b1[..to_read])?;
        f2.read_exact(&mut b2[..to_read])?;
        if b1[..to_read] != b2[..to_read] {
            return Ok(false);
        }
        rem -= to_read as u64;
    }
    Ok(true)
}

// Потоковая проверка валидности UTF-8 блоками по 32 КБ (O(1) RAM, без аллокации всего файла)
fn is_valid_utf8_stream(f: &mut File, off: u64, len: u64) -> io::Result<bool> {
    f.seek(SeekFrom::Start(off))?;
    let mut buf = [0u8; 32 * 1024];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;
    let mut rem = len;

    while rem > 0 {
        let to_read = (rem as usize).min(buf.len() - carry_len);
        buf[..carry_len].copy_from_slice(&carry[..carry_len]);
        f.read_exact(&mut buf[carry_len..carry_len + to_read])?;
        let total = carry_len + to_read;
        rem -= to_read as u64;

        match std::str::from_utf8(&buf[..total]) {
            Ok(_) => carry_len = 0,
            Err(e) => {
                let valid_up_to = e.valid_up_to();
                if e.error_len().is_some() || rem == 0 {
                    return Ok(false);
                }
                carry_len = total - valid_up_to;
                carry[..carry_len].copy_from_slice(&buf[valid_up_to..total]);
            }
        }
    }
    Ok(carry_len == 0)
}

fn write_tree_entry<W: Write>(out: &mut W, path: &str, src: &mut File, off: u64, len: u64) -> io::Result<()> {
    let p_bytes = path.as_bytes();
    out.write_all(&(p_bytes.len() as u16).to_le_bytes())?;
    out.write_all(p_bytes)?;
    out.write_all(&len.to_le_bytes())?;
    src.seek(SeekFrom::Start(off))?;
    let mut limited = src.take(len);
    io::copy(&mut limited, out)?;
    Ok(())
}

// Потоковая запись текстового конфликта с маркерами без загрузки файлов в RAM
fn write_streaming_conflict<W: Write>(
    out: &mut W,
    path: &str,
    f1: &mut File,
    off1: u64,
    len1: u64,
    f2: &mut File,
    off2: u64,
    len2: u64,
    their_label: &str,
) -> io::Result<()> {
    let hdr1 = b"<<<<<<< HEAD\n";
    let sep = b"\n=======\n";
    let ftr = format!("\n>>>>>>> {}\n", their_label);
    let total_len = hdr1.len() as u64 + len1 + sep.len() as u64 + len2 + ftr.len() as u64;

    let p_bytes = path.as_bytes();
    out.write_all(&(p_bytes.len() as u16).to_le_bytes())?;
    out.write_all(p_bytes)?;
    out.write_all(&total_len.to_le_bytes())?;

    out.write_all(hdr1)?;
    f1.seek(SeekFrom::Start(off1))?;
    io::copy(&mut f1.take(len1), out)?;
    out.write_all(sep)?;
    f2.seek(SeekFrom::Start(off2))?;
    io::copy(&mut f2.take(len2), out)?;
    out.write_all(ftr.as_bytes())
}

pub fn merge_streams_3way<Rb: Read, R1: Read, R2: Read, W: Write>(
    base_opt: Option<&mut Rb>,
    ours_r: &mut R1,
    theirs_r: &mut R2,
    their_label: &str,
    strategy: Option<&str>,
    out: &mut W,
) -> io::Result<usize> {
    let mut m1 = [0u8; 8];
    let mut m2 = [0u8; 8];
    ours_r.read_exact(&mut m1)?;
    theirs_r.read_exact(&mut m2)?;

    if &m1 == TREE_MAGIC && &m2 == TREE_MAGIC {
        let (dir1, idx1_p) = spool_and_external_sort(ours_r, "ours")?;
        let (dir2, idx2_p) = spool_and_external_sort(theirs_r, "theirs")?;

        let mut base_info: Option<(PathBuf, PathBuf)> = None;
        if let Some(br) = base_opt {
            let mut mb = [0u8; 8];
            if br.read_exact(&mut mb).is_ok() && &mb == TREE_MAGIC {
                if let Ok(bi) = spool_and_external_sort(br, "base") {
base_info = Some(bi);
}
}
}
let res = (|| -> io::Result<usize> {
let mut f1 = File::open(dir1.join("payload.bin"))?;
let mut f2 = File::open(dir2.join("payload.bin"))?;
let mut fb_opt = match &base_info {
Some((db, _)) => Some(File::open(db.join("payload.bin"))?),
None => None,
};
let mut c1 = SortedCursor::open(&idx1_p)?;
let mut c2 = SortedCursor::open(&idx2_p)?;
let mut cb_opt = match &base_info {
Some((_, ib)) => Some(SortedCursor::open(ib)?),
None => None,
};
let mut conflicts = 0;
out.write_all(TREE_MAGIC)?;
loop {
let min_path = [
cb_opt.as_ref().and_then(|c| c.current.as_ref().map(|e| e.path.as_str())),
c1.current.as_ref().map(|e| e.path.as_str()),
c2.current.as_ref().map(|e| e.path.as_str()),
]
.into_iter()
.flatten()
.min_by(|a, b| a.cmp(b))
.map(|s| s.to_string());
let path = match min_path {
None => break,
Some(p) => p,
};
let eb = if let Some(cb) = cb_opt.as_mut() {
if cb.current.as_ref().map(|e| e.path.as_str()) == Some(path.as_str()) {
let e = cb.current.take();
cb.advance()?;
e
} else {
None
}
} else {
None
};
let e1 = if c1.current.as_ref().map(|e| e.path.as_str()) == Some(path.as_str()) {
let e = c1.current.take();
c1.advance()?;
e
} else {
None
};
let e2 = if c2.current.as_ref().map(|e| e.path.as_str()) == Some(path.as_str()) {
let e = c2.current.take();
c2.advance()?;
e
} else {
None
};
match (eb, e1, e2) {
(Some(b), Some(o), Some(t)) => {
if o.len == t.len && files_equal(&mut f1, o.offset, &mut f2, t.offset, o.len)? {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
continue;
}
if let Some(fb) = fb_opt.as_mut() {
let ours_unchanged = o.len == b.len && files_equal(&mut f1, o.offset, fb, b.offset, o.len)?;
let theirs_unchanged = t.len == b.len && files_equal(&mut f2, t.offset, fb, b.offset, t.len)?;
if ours_unchanged && !theirs_unchanged {
write_tree_entry(out, &path, &mut f2, t.offset, t.len)?;
continue;
}
if theirs_unchanged && !ours_unchanged {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
continue;
}
}
conflicts += 1;
match strategy {
Some("theirs") => write_tree_entry(out, &path, &mut f2, t.offset, t.len)?,
Some("ours") => write_tree_entry(out, &path, &mut f1, o.offset, o.len)?,
_ => {
if o.len <= 1024 * 1024
&& t.len <= 1024 * 1024
&& is_valid_utf8_stream(&mut f1, o.offset, o.len)?
&& is_valid_utf8_stream(&mut f2, t.offset, t.len)?
{
write_streaming_conflict(out, &path, &mut f1, o.offset, o.len, &mut f2, t.offset, t.len, their_label)?;
} else {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
let conflict_path = format!("{}.conflict.{}", path, their_label);
write_tree_entry(out, &conflict_path, &mut f2, t.offset, t.len)?;
}
}
}
}
(None, Some(o), Some(t)) => {
if o.len == t.len && files_equal(&mut f1, o.offset, &mut f2, t.offset, o.len)? {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
continue;
}
conflicts += 1;
match strategy {
Some("theirs") => write_tree_entry(out, &path, &mut f2, t.offset, t.len)?,
Some("ours") => write_tree_entry(out, &path, &mut f1, o.offset, o.len)?,
_ => {
if o.len <= 1024 * 1024
&& t.len <= 1024 * 1024
&& is_valid_utf8_stream(&mut f1, o.offset, o.len)?
&& is_valid_utf8_stream(&mut f2, t.offset, t.len)?
{
write_streaming_conflict(out, &path, &mut f1, o.offset, o.len, &mut f2, t.offset, t.len, their_label)?;
} else {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
let conflict_path = format!("{}.conflict.{}", path, their_label);
write_tree_entry(out, &conflict_path, &mut f2, t.offset, t.len)?;
}
}
}
}
(Some(b), Some(o), None) => {
if let Some(fb) = fb_opt.as_mut() {
if o.len == b.len && files_equal(&mut f1, o.offset, fb, b.offset, o.len)? {
continue;
}
}
conflicts += 1;
if strategy != Some("theirs") {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
}
}
(None, Some(o), None) => {
write_tree_entry(out, &path, &mut f1, o.offset, o.len)?;
}
(Some(b), None, Some(t)) => {
if let Some(fb) = fb_opt.as_mut() {
if t.len == b.len && files_equal(&mut f2, t.offset, fb, b.offset, t.len)? {
continue;
}
}
conflicts += 1;
if strategy != Some("ours") {
write_tree_entry(out, &path, &mut f2, t.offset, t.len)?;
}
}
(None, None, Some(t)) => {
write_tree_entry(out, &path, &mut f2, t.offset, t.len)?;
}
(_, None, None) => {}
}
}
out.write_all(&0u16.to_le_bytes())?;
out.flush()?;
Ok(conflicts)
})();
let _ = fs::remove_dir_all(&dir1);
let _ = fs::remove_dir_all(&dir2);
if let Some((db, _)) = base_info {
let _ = fs::remove_dir_all(&db);
}
return res;
}
match strategy {
Some("theirs") => {
out.write_all(&m2)?;
io::copy(theirs_r, out)?;
}
_ => {
out.write_all(&m1)?;
io::copy(ours_r, out)?;
}
}
out.flush()?;
Ok(1)
}

