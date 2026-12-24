use crate::delta::{apply_delta, encode_delta, should_use_patch, similarity_score, similarity_sketch};
use crate::refs::{append_meta_stats, Refs};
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

pub enum DagChunkRef {
    Full { hash: [u8; 32], len: u32 },
    Patch { base_hash: [u8; 32], orig_len: u32, delta: Vec<u8> },
}

use std::io::Read;

fn read_exact_s<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    if *pos + len > buf.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Unexpected EOF in DAG node"));
    }
    let out = &buf[*pos..*pos + len];
    *pos += len;
    Ok(out)
}

fn read_u16_s(buf: &[u8], pos: &mut usize) -> io::Result<u16> {
    let b = read_exact_s(buf, pos, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32_s(buf: &[u8], pos: &mut usize) -> io::Result<u32> {
    let b = read_exact_s(buf, pos, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64_s(buf: &[u8], pos: &mut usize) -> io::Result<u64> {
    let b = read_exact_s(buf, pos, 8)?;
    Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}
struct LazyLsh {
    repo: std::path::PathBuf,
    base_id: u32,
    loaded: bool,
    pack_reader: Option<File>,
    scratch: Vec<u8>,
    candidates: Vec<([u8; 32], CasEntry, u64)>,
    buckets: [HashMap<u16, Vec<usize>>; 4],
}

impl LazyLsh {
    fn new(repo: &Path, base_id: u32) -> Self {
        Self {
            repo: repo.to_path_buf(),
            base_id,
            loaded: false,
            pack_reader: None,
            scratch: Vec::new(),
            candidates: Vec::new(),
            buckets: std::array::from_fn(|_| HashMap::new()),
        }
    }

    fn ensure_loaded(&mut self) -> io::Result<()> {
        if self.loaded {
            return Ok(());
        }
        self.loaded = true;
        if self.base_id == 0 || !crate::mask_path(&self.repo, self.base_id).exists() || !self.repo.join("cas.pack").exists() {
            return Ok(());
        }
        let base_m = Smask::from_file(&crate::mask_path(&self.repo, self.base_id))?;
        let mut pr = File::open(self.repo.join("cas.pack"))?;
        for (h, entry) in base_m.dict {
            let disk_len = (entry.len & !crate::COMPRESSED_FLAG) as usize;
            if disk_len >= 512 {
                self.scratch.resize(disk_len, 0);
                use std::io::Seek;
                pr.seek(std::io::SeekFrom::Start(entry.offset))?;
                pr.read_exact(&mut self.scratch)?;
                let dec = crate::decode_cas_bytes(&self.scratch, (entry.len & crate::COMPRESSED_FLAG) != 0)?;
                if dec.len() >= 512 {
                    let sk = similarity_sketch(&dec);
                    let idx = self.candidates.len();
                    self.candidates.push((h, entry, sk));
                    for band in 0..4 {
                        let key = ((sk >> (band * 16)) & 0xFFFF) as u16;
                        self.buckets[band].entry(key).or_default().push(idx);
                    }
                }
            }
        }
        self.pack_reader = Some(pr);
        Ok(())
    }

    fn find_patch(&mut self, chunk: &[u8]) -> io::Result<Option<([u8; 32], CasEntry, Vec<u8>)>> {
        if chunk.len() < 512 {
            return Ok(None);
        }
        self.ensure_loaded()?;
        if self.candidates.is_empty() {
            return Ok(None);
        }
        let pr = match self.pack_reader.as_mut() {
            Some(p) => p,
            None => return Ok(None),
        };
        let sk = similarity_sketch(chunk);
        let mut seen = HashSet::new();
        let mut cands: Vec<(u32, usize)> = Vec::new();
        for band in 0..4 {
            let key = ((sk >> (band * 16)) & 0xFFFF) as u16;
            if let Some(bucket) = self.buckets[band].get(&key) {
for &idx in bucket.iter().take(16) {
if seen.insert(idx) {
let sc = similarity_score(sk, self.candidates[idx].2);
if sc >= 48 {
cands.push((sc, idx));
}
}
}
}
}
cands.sort_unstable_by(|a, b| b.0.cmp(&a.0));
let mut best_patch: Option<([u8; 32], CasEntry, Vec<u8>)> = None;
for (_, idx) in cands.into_iter().take(3) {
let (b_hash, b_entry, _) = self.candidates[idx];
let disk_len = (b_entry.len & !crate::COMPRESSED_FLAG) as usize;
self.scratch.resize(disk_len, 0);
use std::io::Seek;
if pr.seek(std::io::SeekFrom::Start(b_entry.offset)).is_ok() && pr.read_exact(&mut self.scratch).is_ok() {
if let Ok(b_dec) = crate::decode_cas_bytes(&self.scratch, (b_entry.len & crate::COMPRESSED_FLAG) != 0) {
let delta = encode_delta(&b_dec, chunk);
if should_use_patch(b_dec.len(), chunk.len(), &delta) {
if best_patch.as_ref().map_or(true, |(_, _, d)| delta.len() < d.len()) {
best_patch = Some((b_hash, b_entry, delta));
}
}
}
}
}
Ok(best_patch)
}
}
struct DagBuildCtx<'a, W: Write> {
index: &'a mut HashMap<[u8; 32], CasEntry>,
pack_offset: &'a mut u64,
pack_writer: &'a mut BufWriter<W>,
dict_map: &'a mut HashMap<[u8; 32], u32>,
dict_list: &'a mut Vec<([u8; 32], CasEntry)>,
lsh: &'a mut LazyLsh,
new_b: u64,
dedup_b: u64,
patch_cnt: usize,
patch_b: u64,
}fn register_existing_ref<W: Write>(ctx: &mut DagBuildCtx<'_, W>, hash: [u8; 32], entry: CasEntry) {
    ctx.dict_map.entry(hash).or_insert_with(|| {
        let idx = ctx.dict_list.len() as u32;
        ctx.dict_list.push((hash, entry));
        idx
    });
}
fn store_blob<W: Write>(ctx: &mut DagBuildCtx<'_, W>, data: &[u8]) -> io::Result<[u8; 32]> {
    let hash: [u8; 32] = Sha256::digest(data).into();
    let entry = if let Some(&existing) = ctx.index.get(&hash) {
        ctx.dedup_b += data.len() as u64;
        existing
    } else {
        let (comp, is_comp) = crate::maybe_compress_chunk(data);
        let payload: &[u8] = if is_comp { &comp } else { data };
        let stored_len = if is_comp {
            (payload.len() as u32) | crate::COMPRESSED_FLAG
        } else {
            payload.len() as u32
        };
        let e = CasEntry {
            offset: *ctx.pack_offset,
            len: stored_len,
        };
        *ctx.pack_offset += payload.len() as u64;
        ctx.pack_writer.write_all(payload)?;
        ctx.index.insert(hash, e);
        ctx.new_b += payload.len() as u64;
        e
    };

    ctx.dict_map.entry(hash).or_insert_with(|| {
        let idx = ctx.dict_list.len() as u32;
        ctx.dict_list.push((hash, entry));
        idx
    });

    Ok(hash)
}
fn build_file_node<W: Write>(ctx: &mut DagBuildCtx<'_, W>, path: &Path) -> io::Result<([u8; 32], u64)> {
    let file = File::open(path)?;
    let mut cdc = crate::FastCdc::new(file);
    let mut chunks: Vec<DagChunkRef> = Vec::new();
    let mut total_size = 0u64;

    while let Some(chunk) = cdc.next_chunk()? {
        let clen = chunk.len() as u32;
        total_size += clen as u64;
        let chash: [u8; 32] = Sha256::digest(&chunk).into();

        if let Some(&existing) = ctx.index.get(&chash) {
            ctx.dedup_b += clen as u64;
            register_existing_ref(ctx, chash, existing);
            chunks.push(DagChunkRef::Full { hash: chash, len: clen });
            continue;
        }

        // Lazy LSH search for similar base chunk
        let best_patch = ctx.lsh.find_patch(&chunk)?;
        if let Some((b_hash, b_entry, delta)) = best_patch {
            ctx.patch_cnt += 1;
            ctx.patch_b += delta.len() as u64;
            ctx.dedup_b += chunk.len().saturating_sub(delta.len()) as u64;
            register_existing_ref(ctx, b_hash, b_entry);
            chunks.push(DagChunkRef::Patch { base_hash: b_hash, orig_len: clen, delta });
            continue;
        }

        let stored_hash = store_blob(ctx, &chunk)?;
        chunks.push(DagChunkRef::Full { hash: stored_hash, len: clen });
    }

    let mut node_buf = Vec::with_capacity(1 + 8 + 4 + chunks.len() * 38);
    node_buf.push(NODE_FILE);
    node_buf.extend_from_slice(&total_size.to_le_bytes());
    node_buf.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for c in chunks {
        match c {
            DagChunkRef::Full { hash, len } => {
                node_buf.push(0x00);
                node_buf.extend_from_slice(&hash);
                node_buf.extend_from_slice(&len.to_le_bytes());
            }
            DagChunkRef::Patch { base_hash, orig_len, delta } => {
                node_buf.push(0x01);
                node_buf.extend_from_slice(&base_hash);
                node_buf.extend_from_slice(&orig_len.to_le_bytes());
                node_buf.extend_from_slice(&(delta.len() as u32).to_le_bytes());
                node_buf.extend_from_slice(&delta);
            }
        }
    }

    let node_hash = store_blob(ctx, &node_buf)?;
    Ok((node_hash, total_size))
}

fn path_hash64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn load_stat_cache(repo: &Path) -> HashMap<u64, (u64, u128, [u8; 32])> {
    let mut map = HashMap::new();
    if let Ok(raw) = fs::read_to_string(repo.join("stat_cache.tsv")) {
        for line in raw.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() == 4 {
                if let (Ok(ph), Ok(sz), Ok(mt), Ok(hb)) = (
                    parts[0].parse::<u64>(),
                    parts[1].parse::<u64>(),
                    parts[2].parse::<u128>(),
                    hex_to_32(parts[3]),
                ) {
                    map.insert(ph, (sz, mt, hb));
                }
            }
        }
    }
    map
}

fn save_stat_cache(repo: &Path, cache: &HashMap<u64, (u64, u128, [u8; 32])>) -> io::Result<()> {
    let mut out = String::with_capacity(cache.len() * 88);
    for (ph, (sz, mt, h)) in cache {
        let hex: String = h.iter().map(|b| format!("{:02x}", b)).collect();
        out.push_str(&format!("{}\t{}\t{}\t{}\n", ph, sz, mt, hex));
    }
    crate::tx::atomic_write(&repo.join("stat_cache.tsv"), out.as_bytes())
}

fn hex_to_32(s: &str) -> Result<[u8; 32], ()> {
    if s.len() != 64 {
        return Err(());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| ())?;
    }
    Ok(out)
}

fn build_file_node_cached<W: Write>(
    ctx: &mut DagBuildCtx<'_, W>,
    file_path: &Path,
    meta: &fs::Metadata,
    rel_key: u64,
    stat_cache: &mut HashMap<u64, (u64, u128, [u8; 32])>,
) -> io::Result<([u8; 32], u64)> {
    let sz = meta.len();
    let mt = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    if mt > 0 {
        if let Some(&(c_sz, c_mt, c_hash)) = stat_cache.get(&rel_key) {
            if c_sz == sz && c_mt == mt {
                if let Some(&entry) = ctx.index.get(&c_hash) {
                    ctx.dedup_b += sz;
                    ctx.dict_map.entry(c_hash).or_insert_with(|| {
                        let idx = ctx.dict_list.len() as u32;
                        ctx.dict_list.push((c_hash, entry));
                        idx
                    });
                    return Ok((c_hash, sz));
                }
            }
        }
    }
    let (h, real_sz) = build_file_node(ctx, file_path)?;
    if mt > 0 {
        stat_cache.insert(rel_key, (real_sz, mt, h));
    }
    Ok((h, real_sz))
}

fn build_tree_node<W: Write>(
    ctx: &mut DagBuildCtx<'_, W>,
    root: &Path,
    dir: &Path,
    stat_cache: &mut HashMap<u64, (u64, u128, [u8; 32])>,
) -> io::Result<([u8; 32], u64)> {
    let mut dir_entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    dir_entries.sort_by_key(|e| e.file_name());

    let mut nodes: Vec<DagEntry> = Vec::new();
    let mut total_size = 0u64;

    for entry in dir_entries {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy().into_owned();
        if name == ".smk" || name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let (sub_hash, sub_size) = build_tree_node(ctx, root, &path, stat_cache)?;
            total_size += sub_size;
            nodes.push(DagEntry { is_dir: true, name, hash: sub_hash, size: sub_size });
        } else if meta.is_file() {
            let rel_str = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let (file_hash, file_size) = build_file_node_cached(ctx, &path, &meta, path_hash64(&rel_str), stat_cache)?;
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

    let tree_hash = store_blob(ctx, &tree_buf)?;
    Ok((tree_hash, total_size))
}
pub fn ingest_dir_dag(repo: &Path, root_dir: &Path, base: Option<u32>, message: &str) -> io::Result<u32> {
    ingest_dir_dag_with_parent(repo, root_dir, base, None, message)
}

pub fn ingest_dir_dag_with_parent(repo: &Path, root_dir: &Path, base: Option<u32>, second_parent: Option<u32>, message: &str) -> io::Result<u32> {
    let tx = crate::tx::TxGuard::begin(repo)?;
    let mut index = crate::load_index(repo)?;
    let mut r = Refs::load(repo)?;
    let versions = crate::get_versions(repo)?;
    let epoch_id = versions.last().copied().unwrap_or(0) + 1;
    let base_id = base.unwrap_or_else(|| r.branches.get(&r.head).copied().unwrap_or(0));

    let mut lazy_lsh = LazyLsh::new(repo, base_id);
let pack_file = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
let mut pack_offset = pack_file.metadata()?.len();
let mut pack_writer = BufWriter::with_capacity(64 * 1024, pack_file);
let mut dict_map: HashMap<[u8; 32], u32> = HashMap::new();
let mut dict_list: Vec<([u8; 32], CasEntry)> = Vec::new();
let mut ctx = DagBuildCtx {
index: &mut index,
pack_offset: &mut pack_offset,
pack_writer: &mut pack_writer,
dict_map: &mut dict_map,
dict_list: &mut dict_list,
lsh: &mut lazy_lsh,
new_b: 0,
dedup_b: 0,
patch_cnt: 0,
patch_b: 0,
};let mut stat_cache = load_stat_cache(repo);
let (root_hash, logical_size) = build_tree_node(&mut ctx, root_dir, root_dir, &mut stat_cache)?;
save_stat_cache(repo, &stat_cache)?;let mut root_descriptor = Vec::with_capacity(40);
root_descriptor.extend_from_slice(DAG_MAGIC);
root_descriptor.extend_from_slice(&root_hash);
let desc_hash = store_blob(&mut ctx, &root_descriptor)?;
let (new_b, dedup_b, patch_cnt, patch_b) = (ctx.new_b, ctx.dedup_b, ctx.patch_cnt, ctx.patch_b);
drop(ctx);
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
append_meta_stats(repo, epoch_id, &cur_branch, message, logical_size, patch_cnt, patch_b, new_b)?;
if let Some(p2) = second_parent { crate::refs::record_merge_parent(repo, epoch_id, p2)?; }
tx.commit()?;
eprintln!(
"[smk] [{}] v{} (Merkle DAG) | root: {:02x}{:02x}{:02x}{:02x}.. | logical: {} B | new: {} B | patch: {} ({} B) | dedup: {} B",
cur_branch,
epoch_id,
root_hash[0],
root_hash[1],
root_hash[2],
root_hash[3],
logical_size,
new_b,
patch_cnt,
patch_b,
dedup_b
);
Ok(epoch_id)
}
fn read_cas_decoded(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, hash: &[u8; 32], missing_msg: &str) -> io::Result<Vec<u8>> {
    let entry = index.get(hash).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, missing_msg))?;
    let slice = crate::slice_entry(mmap, *entry)?;
    crate::decode_cas_bytes(slice, (entry.len & crate::COMPRESSED_FLAG) != 0)
}

pub fn parse_tree_node(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, hash: &[u8; 32]) -> io::Result<Vec<DagEntry>> {
    let raw_vec = read_cas_decoded(mmap, index, hash, "DAG TreeNode missing in CAS")?;
    let raw = raw_vec.as_slice();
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

pub fn parse_file_node(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, hash: &[u8; 32]) -> io::Result<(u64, Vec<DagChunkRef>)> {
    let raw_vec = read_cas_decoded(mmap, index, hash, "DAG FileNode missing in CAS")?;
    let raw = raw_vec.as_slice();
    if Sha256::digest(raw).as_slice() != hash {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Corrupted DAG FileNode in CAS"));
    }
    let mut pos = 0;
    if read_exact_s(raw, &mut pos, 1)?[0] != NODE_FILE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected FileNode opcode"));
    }
    let total_size = read_u64_s(raw, &mut pos)?;
    let count = read_u32_s(raw, &mut pos)? as usize;
    let mut chunks = Vec::with_capacity(count.min(65536));
    for _ in 0..count {
        let kind = read_exact_s(raw, &mut pos, 1)?[0];
        let mut h = [0u8; 32];
        h.copy_from_slice(read_exact_s(raw, &mut pos, 32)?);
        let clen = read_u32_s(raw, &mut pos)?;
        match kind {
            0x00 => chunks.push(DagChunkRef::Full { hash: h, len: clen }),
            0x01 => {
                let dlen = read_u32_s(raw, &mut pos)? as usize;
                let delta = read_exact_s(raw, &mut pos, dlen)?.to_vec();
                chunks.push(DagChunkRef::Patch { base_hash: h, orig_len: clen, delta });
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Unknown FileNode chunk opcode")),
        }
    }
    Ok((total_size, chunks))
}

fn write_dag_chunk<W: Write>(
    mmap: &Mmap,
    index: &HashMap<[u8; 32], CasEntry>,
    cref: &DagChunkRef,
    patch_buf: &mut Vec<u8>,
    out: &mut W,
    offset: usize,
    len: usize,
) -> io::Result<()> {
    let (base_hash, expected_len) = match cref {
        DagChunkRef::Full { hash, len } => (hash, *len as usize),
        DagChunkRef::Patch { base_hash, orig_len, .. } => (base_hash, *orig_len as usize),
    };
    let entry = index.get(base_hash)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "CAS chunk missing"))?;
    let result = crate::with_cas_verified(mmap, *entry, base_hash, |base_data| {
        let data: &[u8] = match cref {
            DagChunkRef::Full { .. } => base_data,
            DagChunkRef::Patch { delta, .. } => {
                apply_delta(base_data, delta, patch_buf)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                patch_buf.as_slice()
            }
        };
        if data.len() != expected_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DAG chunk length mismatch"));
        }
        let end = offset.checked_add(len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "DAG chunk range overflow"))?;
        if end > data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "DAG chunk range exceeds payload"));
        }
        out.write_all(&data[offset..end])
    })?;
    if result.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "DAG CAS chunk missing or failed integrity verification"));
    }
    Ok(())
}
pub fn checkout_dag(repo: &Path, root_hash: &[u8; 32], target_dir: &Path) -> io::Result<()> {
let index = crate::load_index(repo)?;
let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
fs::create_dir_all(target_dir)?;
checkout_tree_rec(&mmap, &index, root_hash, target_dir)
}
fn checkout_tree_rec(mmap: &Mmap, index: &HashMap<[u8; 32], CasEntry>, tree_hash: &[u8; 32], cur_dir: &Path) -> io::Result<()> {
let mut patch_buf = Vec::new();
for item in parse_tree_node(mmap, index, tree_hash)? {
let safe_name = sanitize_rel_path(&item.name)?;
let full = cur_dir.join(safe_name);
if item.is_dir {
fs::create_dir_all(&full)?;
checkout_tree_rec(mmap, index, &item.hash, &full)?;
} else {
let (_, chunks) = parse_file_node(mmap, index, &item.hash)?;
let mut out = BufWriter::new(File::create(&full)?);
for cref in &chunks {
let chunk_len = match cref {
DagChunkRef::Full { len, .. } => *len as usize,
DagChunkRef::Patch { orig_len, .. } => *orig_len as usize,
};
write_dag_chunk(mmap, index, cref, &mut patch_buf, &mut out, 0, chunk_len)?;
}
out.flush()?;
}
}
Ok(())
}
pub fn read_virtual_file_from<W: Write>(
mmap: &Mmap,
index: &HashMap<[u8; 32], CasEntry>,
root_hash: &[u8; 32],
rel_file: &str,
offset: u64,
max_len: Option<u64>,
out: &mut W,
) -> io::Result<u64> {
let clean = sanitize_rel_path(rel_file)?;
let mut cur_hash = *root_hash;
let parts: Vec<String> = clean.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
for (i, part) in parts.iter().enumerate() {
let entries = parse_tree_node(mmap, index, &cur_hash)?;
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
let (total_size, chunks) = parse_file_node(mmap, index, &entry.hash)?;
if offset >= total_size {
return Ok(0);
}
let mut rem_to_read = max_len.unwrap_or(total_size - offset).min(total_size - offset);
let mut written = 0u64;
let mut pos = 0u64;
let mut patch_buf = Vec::new();
for cref in &chunks {
let clen = match cref {
DagChunkRef::Full { len, .. } => *len as u64,
DagChunkRef::Patch { orig_len, .. } => *orig_len as u64,
};
let c_end = pos + clen;
if c_end <= offset {
pos = c_end;
continue;
}
if rem_to_read == 0 {
break;
}
let start_in_chunk = offset.saturating_sub(pos) as usize;
let avail = (clen as usize).saturating_sub(start_in_chunk);
let take = (avail as u64).min(rem_to_read) as usize;
write_dag_chunk(mmap, index, cref, &mut patch_buf, out, start_in_chunk, take)?;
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
read_virtual_file_from(&mmap, &index, root_hash, rel_file, offset, max_len, out)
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













