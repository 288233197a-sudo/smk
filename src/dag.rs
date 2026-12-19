use crate::refs::Refs;
use crate::smask::{CasEntry, Inst, Smask};
use crate::tree::sanitize_rel_path;
use memmap2::Mmap;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub const DAG_MAGIC: &[u8; 8] = b"SMKDAG\x01\x00";
const NODE_TREE: u8 = 0x01;
const NODE_FILE: u8 = 0x02;

pub struct DagEntry {
    pub is_dir: bool,
    pub name: String,
    pub hash: [u8; 32],
    pub size: u64,
}

fn read_exact_s<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = pos.checked_add(len).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Overflow in DAG node"))?;
    if end > buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Truncated DAG node"));
    }
    let s = &buf[*pos..end];
    *pos = end;
    Ok(s)
}

fn read_u16_s(buf: &[u8], pos: &mut usize) -> io::Result<u16> {
    Ok(u16::from_le_bytes(read_exact_s(buf, pos, 2)?.try_into().unwrap()))
}

fn read_u32_s(buf: &[u8], pos: &mut usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(read_exact_s(buf, pos, 4)?.try_into().unwrap()))
}

fn read_u64_s(buf: &[u8], pos: &mut usize) -> io::Result<u64> {
    Ok(u64::from_le_bytes(read_exact_s(buf, pos, 8)?.try_into().unwrap()))
}

fn store_blob<W: Write>(
    data: &[u8],
    index: &mut HashMap<[u8; 32], CasEntry>,
    pack_offset: &mut u64,
    pack_writer: &mut W,
    dict_map: &mut HashMap<[u8; 32], u32>,
    dict_list: &mut Vec<([u8; 32], CasEntry)>,
    new_b: &mut u64,
    dedup_b: &mut u64,
) -> io::Result<[u8; 32]> {
    let hash: [u8; 32] = Sha256::digest(data).into();
    let entry = if let Some(&existing) = index.get(&hash) {
        *dedup_b += data.len() as u64;
        existing
    } else {
        let e = CasEntry {
            offset: *pack_offset,
            len: data.len() as u32,
        };
        *pack_offset += data.len() as u64;
        pack_writer.write_all(data)?;
        index.insert(hash, e);
        *new_b += data.len() as u64;
        e
    };

    dict_map.entry(hash).or_insert_with(|| {
        let idx = dict_list.len() as u32;
        dict_list.push((hash, entry));
        idx
    });

    Ok(hash)
}

fn build_file_node<W: Write>(
    path: &Path,
    index: &mut HashMap<[u8; 32], CasEntry>,
    pack_offset: &mut u64,
    pack_writer: &mut W,
    dict_map: &mut HashMap<[u8; 32], u32>,
    dict_list: &mut Vec<([u8; 32], CasEntry)>,
    new_b: &mut u64,
    dedup_b: &mut u64,
) -> io::Result<([u8; 32], u64)> {
    let file = File::open(path)?;
    let mut cdc = crate::FastCdc::new(file);
    let mut chunks: Vec<([u8; 32], u32)> = Vec::new();
    let mut total_size = 0u64;

    while let Some(chunk) = cdc.next_chunk()? {
        let clen = chunk.len() as u32;
        total_size += clen as u64;
        let chash = store_blob(&chunk, index, pack_offset, pack_writer, dict_map, dict_list, new_b, dedup_b)?;
        chunks.push((chash, clen));
    }

    let mut node_buf = Vec::with_capacity(1 + 8 + 4 + chunks.len() * 36);
    node_buf.push(NODE_FILE);
    node_buf.extend_from_slice(&total_size.to_le_bytes());
    node_buf.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for (h, len) in chunks {
        node_buf.extend_from_slice(&h);
        node_buf.extend_from_slice(&len.to_le_bytes());
    }

    let node_hash = store_blob(&node_buf, index, pack_offset, pack_writer, dict_map, dict_list, new_b, dedup_b)?;
    Ok((node_hash, total_size))
}

fn build_tree_node<W: Write>(
    dir: &Path,
    index: &mut HashMap<[u8; 32], CasEntry>,
    pack_offset: &mut u64,
    pack_writer: &mut W,
    dict_map: &mut HashMap<[u8; 32], u32>,
    dict_list: &mut Vec<([u8; 32], CasEntry)>,
    new_b: &mut u64,
    dedup_b: &mut u64,
) -> io::Result<([u8; 32], u64)> {
    let mut dir_entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    dir_entries.sort_by_key(|e| e.file_name());

    let mut nodes: Vec<DagEntry> = Vec::new();
    let mut total_size = 0u64;

    for entry in dir_entries {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy().into_owned();
        if name == ".smk" || name == ".git" || name == "target" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let (sub_hash, sub_size) = build_tree_node(&path, index, pack_offset, pack_writer, dict_map, dict_list, new_b, dedup_b)?;
            total_size += sub_size;
            nodes.push(DagEntry { is_dir: true, name, hash: sub_hash, size: sub_size });
        } else if meta.is_file() {
            let (file_hash, file_size) = build_file_node(&path, index, pack_offset, pack_writer, dict_map, dict_list, new_b, dedup_b)?;
            total_size += file_size;
            nodes.push(DagEntry { is_dir: false, name, hash: file_hash, size: file_size });
        }
    }

    let mut tree_buf = Vec::new();
    tree_buf.push(NODE_TREE);
    tree_buf.extend_from_slice(&(nodes.len() as u32).to_le_bytes());
    for n in nodes {
        tree_buf.push(if n.is_dir { 2 } else { 1 });
        let nb = n.name.as_bytes();
        if nb.len() > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Entry name too long"));
        }
        tree_buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        tree_buf.extend_from_slice(nb);
        tree_buf.extend_from_slice(&n.hash);
        tree_buf.extend_from_slice(&n.size.to_le_bytes());
    }

    let tree_hash = store_blob(&tree_buf, index, pack_offset, pack_writer, dict_map, dict_list, new_b, dedup_b)?;
    Ok((tree_hash, total_size))
}

pub fn ingest_dir_dag(repo: &Path, root_dir: &Path, base: Option<u32>, message: &str) -> io::Result<u32> {
    let tx = crate::tx::TxGuard::begin(repo)?;
    let mut index = crate::load_index(repo)?;
    let mut r = Refs::load(repo)?;
    let versions = crate::get_versions(repo)?;
    let epoch_id = versions.last().copied().unwrap_or(0) + 1;
    let base_id = base.unwrap_or_else(|| r.branches.get(&r.head).copied().unwrap_or(0));

    let pack_file = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
    let mut pack_offset = pack_file.metadata()?.len();
    let mut pack_writer = BufWriter::with_capacity(512 * 1024, pack_file);

    let mut dict_map: HashMap<[u8; 32], u32> = HashMap::new();
    let mut dict_list: Vec<([u8; 32], CasEntry)> = Vec::new();
    let (mut new_b, mut dedup_b) = (0u64, 0u64);

    let (root_hash, logical_size) = build_tree_node(
        root_dir,
        &mut index,
        &mut pack_offset,
        &mut pack_writer,
        &mut dict_map,
        &mut dict_list,
        &mut new_b,
        &mut dedup_b,
    )?;

    let mut root_descriptor = Vec::with_capacity(40);
    root_descriptor.extend_from_slice(DAG_MAGIC);
    root_descriptor.extend_from_slice(&root_hash);

    let desc_hash = store_blob(
        &root_descriptor,
        &mut index,
        &mut pack_offset,
        &mut pack_writer,
        &mut dict_map,
        &mut dict_list,
        &mut new_b,
        &mut dedup_b,
    )?;

    pack_writer.flush()?;
    drop(pack_writer);
    crate::save_index(repo, &index)?;

    let desc_idx = dict_map[&desc_hash];
    let smask = Smask {
        epoch_id,
        base_epoch_id: base_id,
        target_sha256: desc_hash,
        dict: dict_list,
        instructions: vec![Inst::Keep(desc_idx)],
        drops: Vec::new(),
    };
    let mask_bytes = smask.to_bytes();
    crate::tx::atomic_write(&crate::mask_path(repo, epoch_id), &mask_bytes)?;

    let cur_branch = r.head.clone();
    r.branches.insert(cur_branch.clone(), epoch_id);
    r.save(repo)?;
    crate::append_meta(repo, epoch_id, &cur_branch, message)?;
    tx.commit()?;

    eprintln!(
        "[smk] [{}] v{} (Merkle DAG) | root: {:02x}{:02x}{:02x}{:02x}.. | logical: {} B | new: {} B | dedup: {} B",
        cur_branch,
        epoch_id,
        root_hash[0],
        root_hash[1],
        root_hash[2],
        root_hash[3],
        logical_size,
        new_b,
        dedup_b
    );
    Ok(epoch_id)
}

pub fn parse_tree_node(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, hash: &[u8; 32]) -> io::Result<Vec<DagEntry>> {
    let entry = index.get(hash).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "DAG TreeNode missing in CAS"))?;
    let raw = crate::slice_entry(mmap, *entry)?;
    if Sha256::digest(raw).as_slice() != hash {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Corrupted DAG TreeNode in CAS"));
    }
    let mut pos = 0;
    if read_exact_s(raw, &mut pos, 1)?[0] != NODE_TREE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected TreeNode opcode"));
    }
    let count = read_u32_s(raw, &mut pos)? as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    for _ in 0..count {
        let kind = read_exact_s(raw, &mut pos, 1)?[0];
        let nlen = read_u16_s(raw, &mut pos)? as usize;
        let name = String::from_utf8(read_exact_s(raw, &mut pos, nlen)?.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 in TreeNode"))?;
        let mut h = [0u8; 32];
        h.copy_from_slice(read_exact_s(raw, &mut pos, 32)?);
        let size = read_u64_s(raw, &mut pos)?;
        out.push(DagEntry { is_dir: kind == 2, name, hash: h, size });
    }
    Ok(out)
}

pub fn parse_file_node(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, hash: &[u8; 32]) -> io::Result<(u64, Vec<([u8; 32], u32)>)> {
    let entry = index.get(hash).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "DAG FileNode missing in CAS"))?;
    let raw = crate::slice_entry(mmap, *entry)?;
    if Sha256::digest(raw).as_slice() != hash {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Corrupted DAG FileNode in CAS"));
    }
    let mut pos = 0;
    if read_exact_s(raw, &mut pos, 1)?[0] != NODE_FILE {return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected FileNode opcode"));
}
let total_size = read_u64_s(raw, &mut pos)?;
let count = read_u32_s(raw, &mut pos)? as usize;
let mut chunks = Vec::with_capacity(count.min(65536));
for _ in 0..count {
let mut h = [0u8; 32];
h.copy_from_slice(read_exact_s(raw, &mut pos, 32)?);
let clen = read_u32_s(raw, &mut pos)?;
chunks.push((h, clen));
}
Ok((total_size, chunks))
}
pub fn checkout_dag(repo: &Path, root_hash: &[u8; 32], target_dir: &Path) -> io::Result<()> {
let index = crate::load_index(repo)?;
let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
fs::create_dir_all(target_dir)?;
checkout_tree_rec(&mmap, &index, root_hash, target_dir)
}
fn checkout_tree_rec(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, tree_hash: &[u8; 32], cur_dir: &Path) -> io::Result<()> {
for item in parse_tree_node(mmap, index, tree_hash)? {
let safe_name = sanitize_rel_path(&item.name)?;
let full = cur_dir.join(safe_name);
if item.is_dir {
fs::create_dir_all(&full)?;
checkout_tree_rec(mmap, index, &item.hash, &full)?;
} else {
let (_, chunks) = parse_file_node(mmap, index, &item.hash)?;
let mut out = BufWriter::new(File::create(&full)?);
for (chash, _) in chunks {
let centry = index.get(&chash).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Data chunk missing"))?;
let slice = crate::slice_entry(mmap, *centry)?;
if Sha256::digest(slice).as_slice() != &chash {
return Err(io::Error::new(io::ErrorKind::InvalidData, "Data chunk SHA-256 mismatch"));
}
out.write_all(slice)?;
}
out.flush()?;
}
}
Ok(())
}
pub struct DagDiffStats {
pub added: Vec<String>,
pub removed: Vec<String>,
pub modified: Vec<String>,
pub skipped_subtrees: usize,
}
pub fn diff_dag(repo: &Path, root1: &[u8; 32], root2: &[u8; 32]) -> io::Result<DagDiffStats> {
let index = crate::load_index(repo)?;
let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
let mut stats = DagDiffStats { added: Vec::new(), removed: Vec::new(), modified: Vec::new(), skipped_subtrees: 0 };
diff_trees_rec(&mmap, &index, "", Some(root1), Some(root2), &mut stats)?;
Ok(stats)
}
fn diff_trees_rec(
mmap: &Mmap,
index: &HashMap<[u8; 32], CasEntry>,
prefix: &str,
h1: Option<&[u8; 32]>,
h2: Option<&[u8; 32]>,
stats: &mut DagDiffStats,
) -> io::Result<()> {
if h1 == h2 {
if h1.is_some() {
stats.skipped_subtrees += 1;
}
return Ok(());
}
let list1 = match h1 { Some(h) => parse_tree_node(mmap, index, h)?, None => Vec::new() };
let list2 = match h2 { Some(h) => parse_tree_node(mmap, index, h)?, None => Vec::new() };
let map1: HashMap<String, DagEntry> = list1.into_iter().map(|e| (e.name.clone(), e)).collect();
let map2: HashMap<String, DagEntry> = list2.into_iter().map(|e| (e.name.clone(), e)).collect();
let mut all_names: HashSet<String> = map1.keys().cloned().chain(map2.keys().cloned()).collect();
let mut sorted_names: Vec<String> = all_names.drain().collect();
sorted_names.sort();
for name in sorted_names {
let full = if prefix.is_empty() { name.clone() } else { format!("{}/{}", prefix, name) };
match (map1.get(&name), map2.get(&name)) {
(None, Some(e2)) => {
if e2.is_dir {
diff_trees_rec(mmap, index, &full, None, Some(&e2.hash), stats)?;
} else {
stats.added.push(full);
}
}
(Some(e1), None) => {
if e1.is_dir {
diff_trees_rec(mmap, index, &full, Some(&e1.hash), None, stats)?;
} else {
stats.removed.push(full);
}
}
(Some(e1), Some(e2)) => {
if e1.hash == e2.hash && e1.is_dir == e2.is_dir {
if e1.is_dir {
stats.skipped_subtrees += 1;
}
continue;
}
if e1.is_dir && e2.is_dir {
diff_trees_rec(mmap, index, &full, Some(&e1.hash), Some(&e2.hash), stats)?;
} else {
stats.modified.push(full);
}
}
(None, None) => {}
}
}
Ok(())
}




pub fn read_virtual_file<W: Write>(
    repo: &Path,
    root_hash: &[u8; 32],
    rel_file: &str,
    offset: u64,
    max_len: Option<u64>,
    out: &mut W,
) -> io::Result<u64> {
    let index = crate::load_index(repo)?;
    let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
    let clean = sanitize_rel_path(rel_file)?;
    let mut cur_hash = *root_hash;
    let parts: Vec<String> = clean.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();

    for (i, part) in parts.iter().enumerate() {
        let entries = parse_tree_node(&mmap, &index, &cur_hash)?;
        let entry = entries
            .into_iter()
            .find(|e| &e.name == part)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("Path not found in DAG: {}", rel_file)))?;
        if i + 1 < parts.len() {
            if !entry.is_dir {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("Not a directory: {}", part)));
            }
            cur_hash = entry.hash;
        } else {
            if entry.is_dir {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("Target is a directory: {}", rel_file)));
            }
            let (total_size, chunks) = parse_file_node(&mmap, &index, &entry.hash)?;
            if offset >= total_size {
                return Ok(0);
            }
            let mut rem_to_read = max_len.unwrap_or(total_size - offset).min(total_size - offset);
            let mut written = 0u64;
            let mut pos = 0u64;

            for (chash, clen) in chunks {
                let c_end = pos + clen as u64;
                if c_end <= offset {
                    pos = c_end;
                    continue;
                }
                if rem_to_read == 0 {
                    break;
                }
                let centry = index.get(&chash).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Missing data chunk"))?;
                let slice = crate::slice_entry(&mmap, *centry)?;
                if Sha256::digest(slice).as_slice() != &chash {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "Chunk SHA-256 mismatch"));
                }
                let start_in_chunk = offset.saturating_sub(pos) as usize;
                let avail = slice.len() - start_in_chunk;
                let take = (avail as u64).min(rem_to_read) as usize;
                out.write_all(&slice[start_in_chunk..start_in_chunk + take])?;
                written += take as u64;
                rem_to_read -= take as u64;
                pos = c_end;
            }
            out.flush()?;
            return Ok(written);
        }
    }
    Ok(0)
}
