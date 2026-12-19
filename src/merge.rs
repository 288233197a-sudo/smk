use crate::tree::TREE_MAGIC;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

fn parse_tree_map<R: Read>(reader: &mut R) -> io::Result<BTreeMap<String, Vec<u8>>> {
    let mut map = BTreeMap::new();
    let mut len_buf = [0u8; 2];
    loop {
        reader.read_exact(&mut len_buf)?;
        let path_len = u16::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break;
        }
        let mut path_bytes = vec![0u8; path_len];
        reader.read_exact(&mut path_bytes)?;
        let path = String::from_utf8_lossy(&path_bytes).into_owned();

        let mut size_buf = [0u8; 8];
        reader.read_exact(&mut size_buf)?;
        let size = u64::from_le_bytes(size_buf) as usize;

        let mut data = vec![0u8; size];
        reader.read_exact(&mut data)?;
        map.insert(path, data);
    }
    Ok(map)
}

pub fn merge_streams(
    ours_bytes: &[u8],
    theirs_bytes: &[u8],
    their_label: &str,
    strategy: Option<&str>,
) -> io::Result<(Vec<u8>, usize)> {
    // 1. Both streams are SMKTREE directory snapshots -> structural file-level merge
    if ours_bytes.starts_with(TREE_MAGIC) && theirs_bytes.starts_with(TREE_MAGIC) {
        let mut r_ours = &ours_bytes[TREE_MAGIC.len()..];
        let mut r_theirs = &theirs_bytes[TREE_MAGIC.len()..];

        let mut merged = parse_tree_map(&mut r_ours)?;
        let theirs_map = parse_tree_map(&mut r_theirs)?;
        let mut conflicts = 0;

        for (path, their_data) in theirs_map {
            match merged.get(&path) {
                None => {
                    merged.insert(path, their_data);
                }
                Some(our_data) if our_data == &their_data => {}
                Some(_) => {
                    conflicts += 1;
                    match strategy {
                        Some("theirs") => {
                            merged.insert(path, their_data);
                        }
                        Some("ours") => {}
                        _ => {
                            let conflict_path = format!("{}.conflict.{}", path, their_label);
                            merged.insert(conflict_path, their_data);
                        }
                    }
                }
            }
        }

        let mut out = Vec::new();
        out.extend_from_slice(TREE_MAGIC);
        for (path, data) in merged {
            let p_bytes = path.as_bytes();
            out.write_all(&(p_bytes.len() as u16).to_le_bytes())?;
            out.write_all(p_bytes)?;
            out.write_all(&(data.len() as u64).to_le_bytes())?;
            out.write_all(&data)?;
        }
        out.write_all(&0u16.to_le_bytes())?;
        return Ok((out, conflicts));
    }

    // 2. Raw binary / single-file stream merge
    if ours_bytes == theirs_bytes {
        return Ok((ours_bytes.to_vec(), 0));
    }
    match strategy {
        Some("theirs") => Ok((theirs_bytes.to_vec(), 1)),
        _ => Ok((ours_bytes.to_vec(), 1)),
    }
}
