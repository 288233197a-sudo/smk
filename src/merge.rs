use crate::tree::{sanitize_rel_path, TREE_MAGIC};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;

fn spool_tree_to_temp<R: Read>(reader: &mut R, prefix: &str) -> io::Result<(PathBuf, BTreeMap<String, (u64, u64)>)> {
    let tmp_path = std::env::temp_dir().join(format!("smk_merge_{}_{}.spool", prefix, std::process::id()));
    let mut spool = BufWriter::new(File::create(&tmp_path)?);
    let mut index = BTreeMap::new();
    let mut offset = 0u64;
    let mut len_buf = [0u8; 2];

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
        let copied = io::copy(&mut limited, &mut spool)?;
        if copied != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Unexpected EOF while spooling merge tree"));
        }
        index.insert(clean_path, (offset, size));
        offset += size;
    }
    spool.flush()?;
    Ok((tmp_path, index))
}

fn files_equal(f1: &mut File, off1: u64, f2: &mut File, off2: u64, len: u64) -> io::Result<bool> {
    use std::io::{Seek, SeekFrom};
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

fn write_tree_entry<W: Write>(out: &mut W, path: &str, src: &mut File, off: u64, len: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let p_bytes = path.as_bytes();
    out.write_all(&(p_bytes.len() as u16).to_le_bytes())?;
    out.write_all(p_bytes)?;
    out.write_all(&len.to_le_bytes())?;
    src.seek(SeekFrom::Start(off))?;
    let mut limited = src.take(len);
    io::copy(&mut limited, out)?;
    Ok(())
}

pub fn merge_streams_streaming<R1: Read, R2: Read, W: Write>(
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
        let (p1, idx1) = spool_tree_to_temp(ours_r, "ours")?;
        let (p2, idx2) = spool_tree_to_temp(theirs_r, "theirs")?;

        let res = (|| -> io::Result<usize> {
            let mut f1 = File::open(&p1)?;
            let mut f2 = File::open(&p2)?;
            let mut conflicts = 0;

            out.write_all(TREE_MAGIC)?;

            for (path, &(off1, len1)) in &idx1 {
                match idx2.get(path) {
                    None => write_tree_entry(out, path, &mut f1, off1, len1)?,
                    Some(&(off2, len2)) if len1 == len2 && files_equal(&mut f1, off1, &mut f2, off2, len1)? => {
                        if len1 <= 1024 * 1024 && len2 <= 1024 * 1024 {
                                    use std::io::{Seek, SeekFrom};
                                    let (mut b1, mut b2) = (vec![0u8; len1 as usize], vec![0u8; len2 as usize]);
                                    f1.seek(SeekFrom::Start(off1))?;
                                    f1.read_exact(&mut b1)?;
                                    f2.seek(SeekFrom::Start(off2))?;
                                    f2.read_exact(&mut b2)?;
                                    if let (Ok(t1), Ok(t2)) = (std::str::from_utf8(&b1), std::str::from_utf8(&b2)) {
                                        let merged_txt = format!("<<<<<<< HEAD\n{}\n=======\n{}\n>>>>>>> {}\n", t1.trim_end(), t2.trim_end(), their_label);
                                        let mb = merged_txt.as_bytes();
                                        let pb = path.as_bytes();
                                        out.write_all(&(pb.len() as u16).to_le_bytes())?;
                                        out.write_all(pb)?;
                                        out.write_all(&(mb.len() as u64).to_le_bytes())?;
                                        out.write_all(mb)?;
                                        continue;
  }
}
write_tree_entry(out, path, &mut f1, off1, len1)?;
                    }
                    Some(&(off2, len2)) => {
                        conflicts += 1;
                        match strategy {
                            Some("theirs") => write_tree_entry(out, path, &mut f2, off2, len2)?,
                            Some("ours") => write_tree_entry(out, path, &mut f1, off1, len1)?,
                            _ => {
                                if len1 <= 1024 * 1024 && len2 <= 1024 * 1024 {
                                    use std::io::{Seek, SeekFrom};
                                    let (mut b1, mut b2) = (vec![0u8; len1 as usize], vec![0u8; len2 as usize]);
                                    f1.seek(SeekFrom::Start(off1))?;
                                    f1.read_exact(&mut b1)?;
                                    f2.seek(SeekFrom::Start(off2))?;
                                    f2.read_exact(&mut b2)?;
                                    if let (Ok(t1), Ok(t2)) = (std::str::from_utf8(&b1), std::str::from_utf8(&b2)) {
                                        let merged_txt = format!("<<<<<<< HEAD\n{}\n=======\n{}\n>>>>>>> {}\n", t1.trim_end(), t2.trim_end(), their_label);
                                        let mb = merged_txt.as_bytes();
                                        let pb = path.as_bytes();
                                        out.write_all(&(pb.len() as u16).to_le_bytes())?;
                                        out.write_all(pb)?;
                                        out.write_all(&(mb.len() as u64).to_le_bytes())?;
                                        out.write_all(mb)?;
                                        continue;
  }
}
write_tree_entry(out, path, &mut f1, off1, len1)?;
                                let conflict_path = format!("{}.conflict.{}", path, their_label);
                                write_tree_entry(out, &conflict_path, &mut f2, off2, len2)?;
                            }
                        }
                    }
                }
            }

            for (path, &(off2, len2)) in &idx2 {
                if !idx1.contains_key(path) {
                    write_tree_entry(out, path, &mut f2, off2, len2)?;
                }
            }

            out.write_all(&0u16.to_le_bytes())?;
            out.flush()?;
            Ok(conflicts)
        })();

        let _ = fs::remove_file(&p1);
        let _ = fs::remove_file(&p2);
        return res;
    }

    // Raw binary stream merge in O(1) RAM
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

