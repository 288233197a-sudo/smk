mod fed;
mod git_cli;
mod vfs;
mod stats;
mod tx;
mod dag;
mod delta;
mod merge;
mod net;
mod refs;
mod smask;
mod tree;
mod web;
mod staging;
mod update;

use clap::{Parser, Subcommand};
use delta::{apply_delta, encode_delta, should_use_patch, similarity_score, similarity_sketch};
use memmap2::Mmap;
use refs::Refs;
use sha2::{Digest, Sha256};
use smask::{CasEntry, Inst, Smask};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MIN_CHUNK: usize = 16 * 1024;
const AVG_MASK: u64 = 0x0000_0000_0000_FFFF;
const MAX_CHUNK: usize = 256 * 1024;

#[derive(Parser)]
#[command(
    name = "smk",
    bin_name = "smk",
    version = env!("CARGO_PKG_VERSION"),
    about = "Zero-copy streaming content-addressable version control without working trees"
)]
struct Cli {
    #[arg(short, long, default_value = ".smk", help = "Path to CAS repository directory")]
    repo: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(visible_alias = "create")]
    Init,
    #[command(visible_alias = "snapshot")]
    Snap {
        input: Option<PathBuf>,
        #[arg(short, long, default_value = "snapshot")]
        message: String,
        #[arg(long)]
        base: Option<String>,
    },
    #[command(visible_alias = "stage")]
    Add {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    #[command(visible_alias = "remove")]
    Rm {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    #[command(visible_alias = "unstage")]
    Reset {
        paths: Vec<PathBuf>,
    },
    #[command(visible_alias = "save")]
    Commit {
        #[arg(short, long)]
        message: String,
    },
    #[command(visible_alias = "restore-file")]
    Restore {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[arg(long)]
        staged: bool,
    },
    #[command(visible_alias = "cat")]
    Stream {
        #[arg(default_value = "HEAD")]
        rev: String,
    },
    #[command(visible_alias = "export")]
    Checkout {
        rev: String,
        output: PathBuf,
    },
    #[command(visible_alias = "combine")]
    Merge {
        source: String,
        #[arg(long, help = "Conflict resolution strategy: ours | theirs")]
        strategy: Option<String>,
    },
    #[command(visible_alias = "transplant")]
    Rebase {
        rev: String,
        #[arg(long)]
        onto: String,
    },
    #[command(visible_alias = "compare")]
    Diff {
        rev1: String,
        rev2: String,
        #[arg(long, conflicts_with = "name_status")]
        name_only: bool,
        #[arg(long)]
        name_status: bool,
    },
    #[command(visible_alias = "branches")]
    Branch {
        name: Option<String>,
        #[arg(short, long)]
        switch: bool,
    },
    #[command(visible_alias = "tags")]
    Tag {
        name: Option<String>,
        rev: Option<String>,
    },
    #[command(visible_alias = "history")]
    Log {
        #[arg(short = 'n', long = "max-count")]
        max_count: Option<usize>,
        #[arg(long)]
        oneline: bool,
    },
    #[command(visible_alias = "st")]
    Status {
        #[arg(short, long)]
        short: bool,
        #[arg(long)]
        porcelain: bool,
    },
    #[command(visible_alias = "sw")]
    Switch {
        branch: String,
        #[arg(short = 'c', long)]
        create: bool,
    },
    #[command(visible_alias = "inspect")]
    Show {
        #[arg(default_value = "HEAD")]
        rev: String,
    },
    #[command(visible_alias = "resolve")]
    RevParse {
        rev: String,
    },
    #[command(visible_alias = "tree")]
    LsTree {
        #[arg(default_value = "HEAD")]
        rev: String,
        #[arg(short, long)]
        recursive: bool,
    },
    #[command(visible_alias = "cat-file-stream")]
    CatFile {
        rev: String,
        path: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        len: Option<u64>,
    },
    #[command(visible_alias = "statistics")]
    Stats,
    #[command(visible_alias = "read-file")]
    Read {
        rev: String,
        file: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        len: Option<u64>,
    },
    #[command(visible_alias = "prune")]
    Gc,
    #[command(visible_alias = "import")]
    ImportGit {
        git_repo: PathBuf,
    },
    #[command(visible_alias = "upload")]
    Push {
        remote: String,
        #[arg(default_value = "HEAD")]
        rev: String,
    },
    #[command(visible_alias = "fetch")]
    Pull {
        remote: String,
        version: u32,
        #[arg(short, long, default_value_t = 4)]
        jobs: usize,
    },
    #[command(visible_alias = "mount-fs")]
    Mount {
        #[arg(default_value = "HEAD")]
        rev: String,
        #[arg(short, long, default_value_t = 8085)]
        port: u16,
    },
    #[command(visible_alias = "ui")]
    Web {
        #[arg(short, long, default_value_t = 3000)]
        port: u16,
    },
    #[command(hide = true)]
    Federate {
        #[arg(help = "Subcommand: add | list | sync")]
        action: String,
        #[arg(help = "Path to peer .smk repository (for add)")]
        peer: Option<PathBuf>,
        #[arg(long, help = "Verify SHA-256 of existing peer objects during sync")]
        verify: bool,
    },
    #[command(visible_alias = "server")]
    Serve,
    /// Diagnose the SMK installation and selected repository.
    #[command(visible_alias = "diagnose")]
    Doctor {
        /// Read and SHA-256 verify every indexed CAS object (can take time).
        #[arg(long)]
        deep: bool,
    },
    /// Show SMK version, platform, and selected repository summary.
    #[command(visible_alias = "about")]
    Info,
    /// Check for and install the latest official GitHub release.
    #[command(visible_alias = "upgrade")]
    Update {
        /// Check for a newer release without installing it.
        #[arg(long, conflicts_with = "cargo")]
        check: bool,
        /// Reinstall the latest source from GitHub using Cargo.
        #[arg(long, conflicts_with = "check")]
        cargo: bool,
    },
}

fn build_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for item in &mut table {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *item = seed;
    }
    table
}

pub(crate) struct FastCdc<R: Read> {
    reader: BufReader<R>,
    gear: [u64; 256],
    buf: Vec<u8>,
    eof: bool,
}

impl<R: Read> FastCdc<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader: BufReader::with_capacity(MAX_CHUNK * 2, reader),
            gear: build_gear_table(),
            buf: Vec::with_capacity(MAX_CHUNK),
            eof: false,
        }
    }

    pub(crate) fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        while self.buf.len() < MAX_CHUNK && !self.eof {
            let mut tmp = [0u8; 32 * 1024];
            let n = self.reader.read(&mut tmp)?;
            if n == 0 {
                self.eof = true;
            } else {
                self.buf.extend_from_slice(&tmp[..n]);
            }
        }
        if self.buf.is_empty() {
            return Ok(None);
        }
        if self.buf.len() <= MIN_CHUNK {
            return Ok(Some(std::mem::take(&mut self.buf)));
        }

        let limit = self.buf.len().min(MAX_CHUNK);
        let mut hash: u64 = 0;
        let mut cut = limit;
        for i in 0..limit {
            hash = (hash << 1).wrapping_add(self.gear[self.buf[i] as usize]);
            if i >= MIN_CHUNK && (hash & AVG_MASK) == 0 {
                cut = i + 1;
                break;
            }
        }
        Ok(Some(self.buf.drain(..cut).collect()))
    }
}

pub fn map_pack(repo: &Path) -> io::Result<Option<Mmap>> {
    let file = File::open(repo.join("cas.pack"))?;
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    Ok(Some(unsafe { Mmap::map(&file)? }))
}

pub const COMPRESSED_FLAG: u32 = 0x8000_0000;

pub fn decode_cas_bytes(raw: &[u8], is_compressed: bool) -> io::Result<Vec<u8>> {
    if !is_compressed {
        return Ok(raw.to_vec());
    }
    use flate2::read::DeflateDecoder;
    let mut dec = DeflateDecoder::new(raw);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

pub fn maybe_compress_chunk(chunk: &[u8]) -> (Vec<u8>, bool) {
    if chunk.len() < 128 || chunk.len() > 16384 {
        return (Vec::new(), false);
    }
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    let mut enc = DeflateEncoder::new(Vec::with_capacity(chunk.len() / 2), Compression::fast());
    if enc.write_all(chunk).is_ok() {
        if let Ok(comp) = enc.finish() {
            if comp.len() + 16 < (chunk.len() * 85) / 100 {
                return (comp, true);
            }
        }
    }
    (Vec::new(), false)
}
#[inline]
pub fn slice_entry<'a>(mmap: &'a Mmap, entry: CasEntry) -> io::Result<&'a [u8]> {
    let start = entry.offset as usize;
    let end = start + ((entry.len & !COMPRESSED_FLAG) as usize);
    mmap.get(start..end)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "CAS offset out of bounds"))
}

pub fn read_cas_verified(mmap: &Mmap, entry: CasEntry, expected_hash: &[u8; 32]) -> io::Result<Vec<u8>> {
    let raw = slice_entry(mmap, entry)?;
    let decoded = decode_cas_bytes(raw, (entry.len & COMPRESSED_FLAG) != 0)?;
    if Sha256::digest(&decoded).as_slice() != expected_hash {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "CAS object SHA-256 mismatch"));
    }
    Ok(decoded)
}

/// Runs a consumer directly on a verified mmap slice for uncompressed CAS objects.
/// Compressed objects use one bounded decoded buffer. None means missing/corrupt data.
pub fn with_cas_verified<T>(
    mmap: &Mmap,
    entry: CasEntry,
    expected_hash: &[u8; 32],
    consume: impl FnOnce(&[u8]) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let raw = match slice_entry(mmap, entry) {
        Ok(raw) => raw,
        Err(_) => return Ok(None),
    };
    if (entry.len & COMPRESSED_FLAG) != 0 {
        let decoded = match decode_cas_bytes(raw, true) {
            Ok(data) => data,
            Err(_) => return Ok(None),
        };
        if Sha256::digest(&decoded).as_slice() != expected_hash {
            return Ok(None);
        }
        Ok(Some(consume(&decoded)?))
    } else {
        if Sha256::digest(raw).as_slice() != expected_hash {
            return Ok(None);
        }
        Ok(Some(consume(raw)?))
    }
}
pub fn load_index(repo: &Path) -> io::Result<HashMap<[u8; 32], CasEntry>> {
    let mut map = HashMap::new();
    let idx_path = repo.join("cas.idx");
    if !idx_path.exists() {
        return Ok(map);
    }
    for rec in fs::read(idx_path)?.chunks_exact(44) {
        let mut h = [0u8; 32];
        h.copy_from_slice(&rec[0..32]);
        let offset = u64::from_le_bytes(rec[32..40].try_into().unwrap());
        let len = u32::from_le_bytes(rec[40..44].try_into().unwrap());
        map.insert(h, CasEntry { offset, len });
    }
    Ok(map)
}

pub fn save_index(repo: &Path, index: &HashMap<[u8; 32], CasEntry>) -> io::Result<()> {
    let mut buf = Vec::with_capacity(index.len() * 44);
    for (h, e) in index {
        buf.extend_from_slice(h);
        buf.extend_from_slice(&e.offset.to_le_bytes());
        buf.extend_from_slice(&e.len.to_le_bytes());
    }
    tx::atomic_write(&repo.join("cas.idx"), &buf)
}

pub fn get_versions(repo: &Path) -> io::Result<Vec<u32>> {
    let mut v = Vec::new();
    for entry in fs::read_dir(repo.join("masks"))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(id) = name
            .strip_prefix('v')
            .and_then(|s| s.strip_suffix(".smask"))
            .and_then(|n| n.parse::<u32>().ok())
        {
            v.push(id);
        }
    }
    v.sort_unstable();
    Ok(v)
}

pub fn mask_path(repo: &Path, v: u32) -> PathBuf {
    repo.join("masks").join(format!("v{}.smask", v))
}

pub fn ingest_stream<R: Read>(repo: &Path, reader: R, base: Option<u32>, message: &str) -> io::Result<u32> {
    ingest_stream_with_parent(repo, reader, base, None, message)
}

pub fn ingest_stream_with_parent<R: Read>(
    repo: &Path,
    reader: R,
    base: Option<u32>,
    second_parent: Option<u32>,
    message: &str,
) -> io::Result<u32> {
    use std::io::{Seek, SeekFrom};
    let tx = crate::tx::TxGuard::begin(repo)?;
    let mut index = load_index(repo)?;
    let mut r = Refs::load(repo)?;
    let versions = get_versions(repo)?;
    let epoch_id = versions.last().copied().unwrap_or(0) + 1;
    let base_id = base.unwrap_or_else(|| r.branches.get(&r.head).copied().unwrap_or(0));

    let mut base_candidates: Vec<([u8; 32], CasEntry, u64)> = Vec::new();
    let mut lsh_buckets: [HashMap<u16, Vec<usize>>; 4] = std::array::from_fn(|_| HashMap::new());
    let mut scratch_buf = Vec::new();

    if base_id > 0 && mask_path(repo, base_id).exists() && repo.join("cas.pack").exists() {
        let base_m = Smask::from_file(&mask_path(repo, base_id))?;
        let mut pack_r = File::open(repo.join("cas.pack"))?;
        for (h, entry) in base_m.dict {
            let disk_len = (entry.len & !COMPRESSED_FLAG) as usize;
            if disk_len >= 512 {
                scratch_buf.resize(disk_len, 0);
                pack_r.seek(SeekFrom::Start(entry.offset))?;
                pack_r.read_exact(&mut scratch_buf)?;
                let decoded = decode_cas_bytes(&scratch_buf, (entry.len & COMPRESSED_FLAG) != 0)?;
                let sk = similarity_sketch(&decoded);
                let idx = base_candidates.len();
                base_candidates.push((h, entry, sk));
                for band in 0..4 {
                    let key = ((sk >> (band * 16)) & 0xFFFF) as u16;
                    lsh_buckets[band].entry(key).or_default().push(idx);
                }
            }
        }
    }
    scratch_buf.clear();
    scratch_buf.shrink_to_fit();

    let pack_file = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
    let mut pack_offset = pack_file.metadata()?.len();
    let mut pack_writer = BufWriter::with_capacity(64 * 1024, pack_file);
    let mut pack_reader = File::open(repo.join("cas.pack")).ok();

    let mut dict_map: HashMap<[u8; 32], u32> = HashMap::new();
    let mut dict_list: Vec<([u8; 32], CasEntry)> = Vec::new();
    let mut instructions: Vec<Inst> = Vec::new();
    let mut total_hasher = Sha256::new();

    let mut new_b = 0u64;
    let mut dedup_b = 0u64;
    let mut patch_count = 0usize;
    let mut patch_bytes = 0usize;

    let mut cdc = FastCdc::new(reader);
    while let Some(chunk) = cdc.next_chunk()? {
        total_hasher.update(&chunk);
        let h: [u8; 32] = Sha256::digest(&chunk).into();

        if let Some(&d_idx) = dict_map.get(&h) {
            instructions.push(Inst::Keep(d_idx));
            dedup_b += chunk.len() as u64;
            continue;
        }

        if let Some(&entry) = index.get(&h) {
            let d_idx = dict_list.len() as u32;
            dict_map.insert(h, d_idx);
            dict_list.push((h, entry));
            instructions.push(Inst::Keep(d_idx));
            dedup_b += chunk.len() as u64;
            continue;
        }

        let mut matched_patch: Option<(u32, Vec<u8>)> = None;
        if chunk.len() >= 512 && !base_candidates.is_empty() {
            if let Some(ref mut pr) = pack_reader {
                let sk = similarity_sketch(&chunk);
                let mut seen = HashSet::new();
                let mut best_cand: Option<usize> = None;
                let mut best_dist = u32::MAX;

                for band in 0..4 {
                    let key = ((sk >> (band * 16)) & 0xFFFF) as u16;
                    if let Some(list) = lsh_buckets[band].get(&key) {
                        for &cand_idx in list {
                            if seen.insert(cand_idx) {
                                let dist = (sk ^ base_candidates[cand_idx].2).count_ones();
                                if dist <= 18 && dist < best_dist {
                                    best_dist = dist;
                                    best_cand = Some(cand_idx);
                                }
                            }
                        }
                    }
                }

                if let Some(ci) = best_cand {
                    let (base_h, entry, base_sk) = base_candidates[ci];
                    if similarity_score(base_sk, sk) >= 16 {
                        let disk_len = (entry.len & !COMPRESSED_FLAG) as usize;
                        scratch_buf.resize(disk_len, 0);
                        if pr.seek(SeekFrom::Start(entry.offset)).is_ok() && pr.read_exact(&mut scratch_buf).is_ok() {
                            if let Ok(base_decoded) = decode_cas_bytes(&scratch_buf, (entry.len & COMPRESSED_FLAG) != 0) {
                                let delta = encode_delta(&base_decoded, &chunk);
                                if should_use_patch(base_decoded.len(), chunk.len(), &delta) {
                                    let d_idx = if let Some(&idx) = dict_map.get(&base_h) {
                                        idx
                                    } else {
                                        let idx = dict_list.len() as u32;
                                        dict_map.insert(base_h, idx);
                                        dict_list.push((base_h, entry));
                                        idx
                                    };
                                    matched_patch = Some((d_idx, delta));
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some((d_idx, delta)) = matched_patch {
            patch_count += 1;
            patch_bytes += delta.len();
            dedup_b += (chunk.len() as u64).saturating_sub(delta.len() as u64);
            instructions.push(Inst::Patch { base_idx: d_idx, delta });
        } else {
            let (comp, is_comp) = maybe_compress_chunk(&chunk);
            let payload: &[u8] = if is_comp { &comp } else { &chunk };
            let stored_len = if is_comp {
                (payload.len() as u32) | COMPRESSED_FLAG
            } else {
                payload.len() as u32
            };
            pack_writer.write_all(payload)?;
            let entry = CasEntry {
                offset: pack_offset,
                len: stored_len,
            };
            pack_offset += payload.len() as u64;
            new_b += payload.len() as u64;

            index.insert(h, entry);
            let d_idx = dict_list.len() as u32;
            dict_map.insert(h, d_idx);
            dict_list.push((h, entry));
            instructions.push(Inst::Keep(d_idx));
        }
    }

    pack_writer.flush()?;
    drop(pack_writer);
    save_index(repo, &index)?;

    let target_sha256: [u8; 32] = total_hasher.finalize().into();
    let smask = Smask {
        epoch_id,
        base_epoch_id: base_id,
        target_sha256,
        dict: dict_list,
        instructions,
        drops: Vec::new(),
    };
    let mask_bytes = smask.to_bytes();
    crate::tx::atomic_write(&mask_path(repo, epoch_id), &mask_bytes)?;

    let cur_branch = r.head.clone();
    r.branches.insert(cur_branch.clone(), epoch_id);
    r.save(repo)?;
    refs::append_meta_stats(
        repo,
        epoch_id,
        &cur_branch,
        message,
        new_b + dedup_b + (patch_bytes as u64),
        patch_count,
        patch_bytes as u64,
        new_b,
    )?;
    if let Some(p2) = second_parent {
        refs::record_merge_parent(repo, epoch_id, p2)?;
    }
    tx.commit()?;

    eprintln!(
        "[smk] [{}] v{} | mask: {} B | new: {} B | patch: {} ({} B) | dedup: {} B",
        cur_branch,
        epoch_id,
        mask_bytes.len(),
        new_b,
        patch_count,
        patch_bytes,
        dedup_b
    );
    Ok(epoch_id)
}
pub fn stream_to_writer<W: Write>(repo: &Path, version: u32, writer: &mut W) -> io::Result<()> {
    let _ = load_index(repo)?;
    let mmap = map_pack(repo)?;
    let smask = Smask::from_file(&mask_path(repo, version))?;
    let mut out = BufWriter::with_capacity(64 * 1024, writer);
    let mut patch_buf = Vec::new();

    for inst in &smask.instructions {
        match inst {
            Inst::Keep(d_idx) => {
                let (h, entry) = smask.dict.get(*d_idx as usize)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Dict index out of bounds"))?;
                let local = match mmap.as_ref() {
                    Some(mm) => with_cas_verified(mm, *entry, h, |data| out.write_all(data))?,
                    None => None,
                };
                if local.is_none() {
                    let data = crate::fed::fetch_federated_chunk(repo, h)?;
                    out.write_all(&data)?;
                }
            }
            Inst::Patch { base_idx, delta } => {
                let (base_h, entry) = smask.dict.get(*base_idx as usize)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Base dict index out of bounds"))?;
                let local = match mmap.as_ref() {
                    Some(mm) => with_cas_verified(mm, *entry, base_h, |base_data| {
                        apply_delta(base_data, delta, &mut patch_buf)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        out.write_all(&patch_buf)
                    })?,
                    None => None,
                };
                if local.is_none() {
                    let base_data = crate::fed::fetch_federated_chunk(repo, base_h)?;
                    apply_delta(&base_data, delta, &mut patch_buf)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    out.write_all(&patch_buf)?;
                }
            }
        }
    }
    out.flush()
}
pub fn cmd_checkout(repo: &Path, rev: &str, version: u32, output: &Path) -> io::Result<()> {
    let (mut pipe_r, mut pipe_w) = io::pipe()?;
    let repo_clone = repo.to_path_buf();
    let producer = std::thread::spawn(move || -> io::Result<()> {
        let mut bw = BufWriter::new(&mut pipe_w);
        stream_to_writer(&repo_clone, version, &mut bw)
    });

    let mut magic = [0u8; 8];
    pipe_r.read_exact(&mut magic)?;

    if &magic == dag::DAG_MAGIC {
        let mut rh = [0u8; 32];
        pipe_r.read_exact(&mut rh)?;
        dag::checkout_dag(repo, &rh, output)?;
        eprintln!("[smk] checked out {} (v{}) from Merkle DAG -> {}", rev, version, output.display());
    } else if &magic == tree::TREE_MAGIC {
        tree::unpack_tree(&mut pipe_r, output)?;
        eprintln!("[smk] checked out {} (v{}) as directory -> {}", rev, version, output.display());
    } else {
        let mut out_file = BufWriter::new(File::create(output)?);
        out_file.write_all(&magic)?;
        io::copy(&mut pipe_r, &mut out_file)?;
        out_file.flush()?;
        eprintln!("[smk] checked out {} (v{}) as file -> {}", rev, version, output.display());
    }
    producer
        .join()
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "Decoder thread panicked"))??;
    Ok(())
}

fn ancestor_distances(repo: &Path, start: u32, merge_parents: &HashMap<u32, u32>) -> HashMap<u32, u32> {
    let mut dists = HashMap::new();
    let mut q = std::collections::VecDeque::new();
    if start > 0 {
        dists.insert(start, 0);
        q.push_back((start, 0u32));
    }
    while let Some((v, d)) = q.pop_front() {
        if let Ok(sm) = Smask::from_file(&mask_path(repo, v)) {
            if sm.base_epoch_id > 0 && !dists.contains_key(&sm.base_epoch_id) {
                dists.insert(sm.base_epoch_id, d + 1);
                q.push_back((sm.base_epoch_id, d + 1));
            }
        }
        if let Some(&p2) = merge_parents.get(&v) {
            if p2 > 0 && !dists.contains_key(&p2) {
                dists.insert(p2, d + 1);
                q.push_back((p2, d + 1));
            }
        }
    }
    dists
}

fn find_merge_bases(repo: &Path, v1: u32, v2: u32) -> Vec<u32> {
    let merge_parents = refs::load_merge_parents(repo);
    let d1 = ancestor_distances(repo, v1, &merge_parents);
    let d2 = ancestor_distances(repo, v2, &merge_parents);

    let mut common: Vec<(u32, u32)> = d1
        .into_iter()
        .filter_map(|(ep, dist1)| d2.get(&ep).map(|&dist2| (ep, dist1 + dist2)))
        .collect();
    if common.is_empty() {
        return Vec::new();
    }
    common.sort_by(|(ep_a, sum_a), (ep_b, sum_b)| sum_a.cmp(sum_b).then_with(|| ep_a.cmp(ep_b)));

    let mut bases: Vec<u32> = Vec::new();
    for (cand, _) in common {
        let is_ancestor = bases
            .iter()
            .any(|&b| ancestor_distances(repo, b, &merge_parents).contains_key(&cand));
        if !is_ancestor {
            bases.push(cand);
        }
    }
    bases
}

fn read_epoch_descriptor(repo: &Path, ver: u32) -> io::Result<Vec<u8>> {
    let (mut pr, mut pw) = io::pipe()?;
    let repo_c = repo.to_path_buf();
    let h = std::thread::spawn(move || -> io::Result<()> {
        let mut bw = BufWriter::new(&mut pw);
        let _ = stream_to_writer(&repo_c, ver, &mut bw);
        Ok(())
    });
    let mut head = Vec::with_capacity(40);
    (&mut pr).take(40).read_to_end(&mut head)?;
    drop(pr);
    let _ = h.join();
    Ok(head)
}

fn spawn_epoch_tree_reader(
    repo: &Path,
    ver: u32,
    tmp_ws: &Path,
    tag: &str,
) -> io::Result<(std::io::PipeReader, std::thread::JoinHandle<io::Result<()>>)> {
    let desc = read_epoch_descriptor(repo, ver)?;
    let (pipe_r, mut pipe_w) = io::pipe()?;

    if desc.len() == 40 && &desc[..8] == dag::DAG_MAGIC {
        let mut rh = [0u8; 32];
        rh.copy_from_slice(&desc[8..40]);
        let repo_c = repo.to_path_buf();
        let dir = tmp_ws.join(tag);
        let h = std::thread::spawn(move || -> io::Result<()> {
            dag::checkout_dag(&repo_c, &rh, &dir)?;
            let mut bw = BufWriter::with_capacity(64 * 1024, &mut pipe_w);
            tree::stream_dir(&dir, &mut bw)?;
            bw.flush()
        });
        Ok((pipe_r, h))
    } else {
        let repo_c = repo.to_path_buf();
        let h = std::thread::spawn(move || -> io::Result<()> {
            let mut bw = BufWriter::with_capacity(64 * 1024, &mut pipe_w);
            stream_to_writer(&repo_c, ver, &mut bw)?;
            bw.flush()
        });
        Ok((pipe_r, h))
    }
}

fn spawn_recursive_base_reader(
    repo: &Path,
    bases: &[u32],
    tmp_ws: &Path,
    depth: usize,
) -> io::Result<Option<(std::io::PipeReader, Vec<std::thread::JoinHandle<io::Result<()>>>)>> {
    if bases.is_empty() {
        return Ok(None);
    }
    let mut workers = Vec::new();
    let (mut acc_r, h0) = spawn_epoch_tree_reader(repo, bases[0], tmp_ws, &format!("b_{}_{}", depth, bases[0]))?;
    workers.push(h0);
    let mut cur_ep = bases[0];

    for &b_ver in bases.iter().skip(1) {
        let (mut next_r, hn) = spawn_epoch_tree_reader(repo, b_ver, tmp_ws, &format!("b_{}_{}", depth, b_ver))?;
        workers.push(hn);

        let sub_bases = if depth < 8 {
            find_merge_bases(repo, cur_ep, b_ver)
        } else {
            Vec::new()
        };
        let sub_opt = spawn_recursive_base_reader(repo, &sub_bases, tmp_ws, depth + 1)?;
        let (out_r, mut out_w) = io::pipe()?;

        let hm = std::thread::spawn(move || -> io::Result<()> {
            let mut bw = BufWriter::with_capacity(64 * 1024, &mut out_w);
            // Передаём None (стандартные маркеры конфликтов), чтобы ни одна из сторон виртуальной базы не терялась молча
            match sub_opt {
                Some((mut sub_r, sub_workers)) => {
                    merge::merge_streams_3way(
                        Some(&mut sub_r),
                        &mut acc_r,
                        &mut next_r,
                        "virtual_base",
                        None,
                        &mut bw,
                    )?;
                    bw.flush()?;
                    for sw in sub_workers {
                        sw.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Sub-base worker panicked"))??;
                    }
                }
                None => {
                    merge::merge_streams_3way::<std::io::PipeReader, _, _, _>(
                        None,
                        &mut acc_r,
                        &mut next_r,
                        "virtual_base",
                        None,
                        &mut bw,
                    )?;
                    bw.flush()?;
                }
            }
            Ok(())
        });
        workers.push(hm);
        acc_r = out_r;
        cur_ep = b_ver;
    }
    Ok(Some((acc_r, workers)))
}

pub fn cmd_merge(repo: &Path, r: &Refs, source: &str, strategy: Option<&str>) -> io::Result<()> {
    let ours_ver = r.resolve("HEAD")?;
    let theirs_ver = r.resolve(source)?;
    let bases = find_merge_bases(repo, ours_ver, theirs_ver);
    let msg = format!("merge '{}' (v{}) into {}", source, theirs_ver, r.head);

    let d1 = read_epoch_descriptor(repo, ours_ver)?;
    let d2 = read_epoch_descriptor(repo, theirs_ver)?;
    let is_dag = d1.len() == 40 && d2.len() == 40 && &d1[..8] == dag::DAG_MAGIC && &d2[..8] == dag::DAG_MAGIC;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_ws = std::env::temp_dir().join(format!("smk_merge_ws_{}_{}", std::process::id(), ts));

    let res = (|| -> io::Result<usize> {
        let mut workers = Vec::new();
        let (mut r_ours, h1) = spawn_epoch_tree_reader(repo, ours_ver, &tmp_ws, "ours")?;
        let (mut r_theirs, h2) = spawn_epoch_tree_reader(repo, theirs_ver, &tmp_ws, "theirs")?;
        workers.push(h1);
        workers.push(h2);

        let base_pipe = spawn_recursive_base_reader(repo, &bases, &tmp_ws, 0)?;
        let (mut out_r, mut out_w) = io::pipe()?;
        let src_label = source.to_string();
        let strat_owned = strategy.map(|s| s.to_string());

        let t_merge = std::thread::spawn(move || -> io::Result<usize> {
            let mut bw = BufWriter::with_capacity(64 * 1024, &mut out_w);
            let c = match base_pipe {
                Some((mut r_base, base_workers)) => {
                    let c = merge::merge_streams_3way(
                        Some(&mut r_base),
                        &mut r_ours,
                        &mut r_theirs,
                        &src_label,
                        strat_owned.as_deref(),
                        &mut bw,
                    )?;
                    bw.flush()?;
                    for bw_h in base_workers {
                        bw_h.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Base worker panicked"))??;
                    }
                    c
                }
                None => {
                    let c = merge::merge_streams_3way::<std::io::PipeReader, _, _, _>(
                        None,
                        &mut r_ours,
                        &mut r_theirs,
                        &src_label,
                        strat_owned.as_deref(),
                        &mut bw,
                    )?;
                    bw.flush()?;
                    c
                }
            };
            Ok(c)
        });

        if is_dag {
            let merged_dir = tmp_ws.join("merged");
            let mut mg = [0u8; 8];
            out_r.read_exact(&mut mg)?;
            tree::unpack_tree(&mut out_r, &merged_dir)?;
            dag::ingest_dir_dag_with_parent(repo, &merged_dir, Some(ours_ver), Some(theirs_ver), &msg)?;
        } else {
            ingest_stream_with_parent(repo, out_r, Some(ours_ver), Some(theirs_ver), &msg)?;
        }

        for w in workers {
            w.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Merge reader panicked"))??;
        }
        t_merge
            .join()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "Merge worker panicked"))?
    })();

    let _ = fs::remove_dir_all(&tmp_ws);
    let conflicts = res?;
    if conflicts > 0 {
        eprintln!("[smk] warning: {} conflict(s) saved with conflict markers", conflicts);
    }
    Ok(())
}
pub fn cmd_init(repo: &Path) -> io::Result<()> {
fs::create_dir_all(repo.join("masks"))?;
File::create(repo.join("cas.pack"))?;
File::create(repo.join("cas.idx"))?;
Refs::load(repo)?.save(repo)?;
eprintln!("[smk] initialized CAS repository at {} (branch: main)", repo.display());
Ok(())
}
fn cmd_diff(repo: &Path, v1: u32, v2: u32, name_only: bool, name_status: bool) -> io::Result<()> {
    let mut b1 = Vec::new();
    let mut b2 = Vec::new();
    if stream_to_writer(repo, v1, &mut b1).is_ok()
        && stream_to_writer(repo, v2, &mut b2).is_ok()
        && b1.len() == 40
        && b2.len() == 40
        && &b1[..8] == dag::DAG_MAGIC
        && &b2[..8] == dag::DAG_MAGIC
    {
        let mut r1 = [0u8; 32];
        let mut r2 = [0u8; 32];
        r1.copy_from_slice(&b1[8..40]);
        r2.copy_from_slice(&b2[8..40]);
        let st = dag::diff_dag(repo, &r1, &r2)?;
        if name_only || name_status {
            for path in &st.added {
                if name_status { println!("A\t{}", path); } else { println!("{}", path); }
            }
            for path in &st.modified {
                if name_status { println!("M\t{}", path); } else { println!("{}", path); }
            }
            for path in &st.removed {
                if name_status { println!("D\t{}", path); } else { println!("{}", path); }
            }
        } else {
            println!("=== Merkle DAG Diff v{} -> v{} (O(log N) subtree skip) ===", v1, v2);
            println!("Skipped unchanged subtrees : {}", st.skipped_subtrees);
            for f in &st.added { println!("  + {}", f); }
            for f in &st.modified { println!("  ~ {}", f); }
            for f in &st.removed { println!("  - {}", f); }
            if st.added.is_empty() && st.modified.is_empty() && st.removed.is_empty() {
                println!("  (no file changes)");
            }
        }
        return Ok(());
    }

    let m1 = Smask::from_file(&mask_path(repo, v1))?;
    let m2 = Smask::from_file(&mask_path(repo, v2))?;
    let map1: HashMap<[u8; 32], u32> = m1.dict.into_iter().map(|(h, e)| (h, e.len)).collect();
    let map2: HashMap<[u8; 32], u32> = m2.dict.into_iter().map(|(h, e)| (h, e.len)).collect();
    let (mut keep_c, mut keep_b, mut ins_c, mut ins_b, mut drop_c, mut drop_b) = (0, 0u64, 0, 0u64, 0, 0u64);
    let (mut patch_c, mut patch_b) = (0usize, 0usize);
    for inst in &m2.instructions {
        if let Inst::Patch { delta, .. } = inst {
            patch_c += 1;
            patch_b += delta.len();
        }
    }
    for (h, len) in &map2 {
        if map1.contains_key(h) {
            keep_c += 1;
            keep_b += *len as u64;
        } else {
            ins_c += 1;
            ins_b += *len as u64;
        }
    }
    for (h, len) in &map1 {
        if !map2.contains_key(h) {
            drop_c += 1;
            drop_b += *len as u64;
        }
    }
    println!("=== Diff v{} -> v{} (Zero-CAS metadata) ===", v1, v2);
    println!("KEEP   : {} chunks ({} B)", keep_c, keep_b);
    println!("PATCH  : {} deltas ({} B in .smask)", patch_c, patch_b);
    println!("INSERT : {} chunks (+{} B in CAS)", ins_c, ins_b);
    println!("DROP   : {} chunks (-{} B)", drop_c, drop_b);
    Ok(())
}

pub fn cmd_rebase(repo: &Path, version: u32, onto: u32) -> io::Result<()> {
let path = mask_path(repo, version);
let mut smask = Smask::from_file(&path)?;
let onto_m = Smask::from_file(&mask_path(repo, onto))?;
let cur_hashes: HashSet<[u8; 32]> = smask.dict.iter().map(|(h, _)| *h).collect();
smask.drops = onto_m
.dict
.into_iter()
.filter(|(h, _)| !cur_hashes.contains(h))
.map(|(h, _)| h)
.collect();
smask.base_epoch_id = onto;
fs::write(&path, smask.to_bytes())?;
eprintln!("[smk] rebased v{} --onto v{} (DROP: {})", version, onto, smask.drops.len());
Ok(())
}
pub fn cmd_gc(repo: &Path) -> io::Result<()> {
    let _lock = tx::RepoLock::acquire(repo)?;
let mut live = HashSet::new();
let mut masks = Vec::new();
for v in get_versions(repo)? {
let m = Smask::from_file(&mask_path(repo, v))?;
for (h, _) in &m.dict {
live.insert(*h);
}
masks.push(m);
}
let old_idx = load_index(repo)?;
let old_mmap = map_pack(repo)?;
let tmp_path = repo.join("cas.pack.tmp");
let mut new_pack = BufWriter::new(File::create(&tmp_path)?);
let mut new_idx = HashMap::new();
let (mut off, mut removed, mut freed) = (0u64, 0usize, 0u64);
for (h, e) in &old_idx {
if live.contains(h) {
if let Some(ref mmap) = old_mmap {
let slice = slice_entry(mmap, *e)?;
new_pack.write_all(slice)?;
new_idx.insert(*h, CasEntry { offset: off, len: e.len });
off += e.len as u64;
}
} else {
removed += 1;
freed += e.len as u64;
}
}
new_pack.flush()?;
drop(new_pack);
drop(old_mmap);
tx::atomic_replace(&tmp_path, &repo.join("cas.pack"))?;
save_index(repo, &new_idx)?;
for mut m in masks {
for (h, e) in &mut m.dict {
if let Some(&upd) = new_idx.get(h) {
*e = upd;
}
}
fs::write(mask_path(repo, m.epoch_id), m.to_bytes())?;
}
eprintln!("[smk] gc: removed {} unreferenced chunks, freed {} B", removed, freed);
Ok(())
}
pub fn cmd_import_git(repo: &Path, git_repo: &Path) -> io::Result<()> {
let out = Command::new("git")
.arg("-C")
.arg(git_repo)
.args(["log", "--reverse", "--format=%H %s"])
.output()?;
if !out.status.success() {
return Err(io::Error::new(io::ErrorKind::Other, "Failed to read git log"));
}
let log = String::from_utf8_lossy(&out.stdout);
for line in log.lines().filter(|l| !l.trim().is_empty()) {
let (hash, msg) = line.split_once(' ').unwrap_or((line, ""));
let mut child = Command::new("git")
.arg("-C")
.arg(git_repo)
.args(["archive", "--format=tar", hash])
.stdout(Stdio::piped())
.spawn()?;
let stdout = child.stdout.take().unwrap();
let clean_msg: String = msg.chars().take(60).collect();
ingest_stream(repo, stdout, None, &clean_msg)?;
child.wait()?;
}
Ok(())
}

fn doctor_check(label: &str, ok: bool, detail: impl AsRef<str>, failures: &mut usize) {
    println!("[{}] {} — {}", if ok { "OK" } else { "FAIL" }, label, detail.as_ref());
    if !ok { *failures += 1; }
}

fn cmd_doctor(repo: &Path, deep: bool) -> io::Result<()> {
    use std::env;
    let mut failures = 0usize;
    println!("SMK Doctor");
    println!("Version: {}", env!("CARGO_PKG_VERSION"));
    println!("Platform: {} / {}", env::consts::OS, env::consts::ARCH);
    doctor_check("Executable", true, "running", &mut failures);
    let cargo = Command::new("cargo").arg("--version").output().map(|o| o.status.success()).unwrap_or(false);
    println!("[INFO] Cargo — {}", if cargo { "available" } else { "not found (optional; required only for cargo install)" });
    let git = Command::new("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false);
    println!("[INFO] Git — {}", if git { "available" } else { "not found (optional)" });
    let ssh = Command::new("ssh").arg("-V").output().map(|o| o.status.success()).unwrap_or(false);
    println!("[INFO] SSH — {}", if ssh { "available" } else { "not found (needed for push/pull)" });

    println!("\nRepository: {}", repo.display());
    if !repo.exists() {
        doctor_check("Repository directory", false, "path does not exist; run 'smk init' or pass --repo", &mut failures);
        println!("\nResult: {} issue(s)", failures);
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("SMK doctor found {} issue(s)", failures)));
    }
    doctor_check("Repository directory", repo.is_dir(), "directory", &mut failures);
    if !repo.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "repository path is not a directory"));
    }

    let required = ["cas.pack", "cas.idx", "refs.tsv", "masks"];
    for name in required {
        let path = repo.join(name);
        let exists = path.exists();
        let kind_ok = if name == "masks" { path.is_dir() } else { path.is_file() };
        doctor_check(&format!("Repository file: {}", name), exists && kind_ok,
            if exists && kind_ok { "present" } else { "missing or wrong file type" }, &mut failures);
    }
    if !repo.join("cas.pack").is_file() || !repo.join("cas.idx").is_file() || !repo.join("masks").is_dir() {
        println!("\nResult: {} issue(s)", failures);
        return Err(io::Error::new(io::ErrorKind::InvalidData, "repository structure is incomplete"));
    }

    let pack_len = fs::metadata(repo.join("cas.pack"))?.len();
    let idx_bytes = fs::read(repo.join("cas.idx"))?;
    let idx_aligned = idx_bytes.len() % 44 == 0;
    doctor_check("CAS index format", idx_aligned,
        format!("{} bytes; record size 44 bytes", idx_bytes.len()), &mut failures);
    if !idx_aligned {
        println!("\nResult: {} issue(s)", failures);
        return Err(io::Error::new(io::ErrorKind::InvalidData, "cas.idx has a truncated record"));
    }
    let index = load_index(repo)?;
    let mut bad_ranges = 0usize;
    for entry in index.values() {
        let len = (entry.len & !COMPRESSED_FLAG) as u64;
        if entry.offset.checked_add(len).map(|end| end <= pack_len) != Some(true) {
            bad_ranges += 1;
        }
    }
    doctor_check("CAS object ranges", bad_ranges == 0,
        format!("{} indexed objects; {} invalid ranges; pack {} bytes", index.len(), bad_ranges, pack_len), &mut failures);

    let versions = get_versions(repo)?;
    println!("[OK] Snapshots — {} snapshot(s){}", versions.len(),
        if versions.is_empty() { " (valid empty repository)" } else { "" });
    let mut invalid_masks = 0usize;
    let mut mask_objects_missing = 0usize;
    for version in &versions {
        match Smask::from_file(&mask_path(repo, *version)) {
            Ok(mask) => {
                for (hash, _) in &mask.dict {
                    if !index.contains_key(hash) { mask_objects_missing += 1; }
                }
            }
            Err(_) => invalid_masks += 1,
        }
    }
    doctor_check("Snapshot manifests", invalid_masks == 0,
        format!("{} checked; {} unreadable", versions.len(), invalid_masks), &mut failures);
    doctor_check("Manifest references", mask_objects_missing == 0,
        format!("{} references to objects absent from cas.idx", mask_objects_missing), &mut failures);

    match Refs::load(repo) {
        Ok(refs) => {
            let head_exists = refs.branches.contains_key(&refs.head);
            let unborn = versions.is_empty() && refs.branches.is_empty();
            doctor_check("HEAD branch", head_exists || unborn,
                if head_exists { format!("{} -> v{}", refs.head, refs.branches[&refs.head]) }
                else if unborn { format!("{} (unborn; no snapshots yet)", refs.head) }
                else { format!("branch '{}' is not present", refs.head) }, &mut failures);
            let mut broken_refs = 0usize;
            for version in refs.branches.values().chain(refs.tags.values()) {
                if !mask_path(repo, *version).is_file() { broken_refs += 1; }
            }
            doctor_check("Branches and tags", broken_refs == 0,
                format!("{} branch(es), {} tag(s), {} missing target(s)", refs.branches.len(), refs.tags.len(), broken_refs), &mut failures);
        }
        Err(err) => doctor_check("refs.tsv", false, err.to_string(), &mut failures),
    }

    let lock = repo.join("repo.lock").exists();
    println!("[{}] Transaction lock — {}", if lock { "WARN" } else { "OK" }, if lock { "repo.lock exists; repository may be in use or recovery may be needed" } else { "no lock file" });
    if lock { failures += 1; }
    let wal = repo.join("wal.log").exists() || repo.join("wal.log.tmp").exists();
    println!("[{}] WAL — {}", if wal { "WARN" } else { "OK" }, if wal { "transaction journal present; inspect before modifying repository" } else { "no pending journal" });
    if wal { failures += 1; }

    if deep && bad_ranges == 0 {
        match map_pack(repo)? {
            Some(mmap) => {
                let mut corrupt = 0usize;
                for (hash, entry) in &index {
                    if read_cas_verified(&mmap, *entry, hash).is_err() { corrupt += 1; }
                }
                doctor_check("Deep SHA-256 verification", corrupt == 0,
                    format!("{} object(s) checked; {} corrupt", index.len(), corrupt), &mut failures);
            }
            None if index.is_empty() => doctor_check("Deep SHA-256 verification", true, "empty CAS pack", &mut failures),
            None => doctor_check("Deep SHA-256 verification", false, "index is non-empty but CAS pack is empty", &mut failures),
        }
    } else if deep {
        println!("[SKIP] Deep SHA-256 verification — invalid object ranges must be fixed first");
    } else {
        println!("[INFO] Deep verification — skipped; run 'smk doctor --deep' to hash all CAS objects");
    }

    println!("\nResult: {} issue(s)", failures);
    if failures == 0 { Ok(()) } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, format!("SMK doctor found {} issue(s)", failures)))
    }
}

fn cmd_info(repo: &Path) -> io::Result<()> {
    println!("SMK {}", env!("CARGO_PKG_VERSION"));
    println!("Platform: {} / {}", std::env::consts::OS, std::env::consts::ARCH);
    println!("Repository: {}", repo.display());
    if !repo.is_dir() {
        println!("Repository status: not initialized");
        return Ok(());
    }
    let pack = fs::metadata(repo.join("cas.pack")).map(|m| m.len()).unwrap_or(0);
    let index = load_index(repo).unwrap_or_default();
    let versions = get_versions(repo).unwrap_or_default();
    let refs = Refs::load(repo).ok();
    println!("Repository status: initialized");
    println!("Snapshots: {}", versions.len());
    println!("CAS objects: {}", index.len());
    println!("CAS pack: {} bytes", pack);
    if let Some(refs) = refs {
        println!("HEAD: {}{}", refs.head, refs.branches.get(&refs.head).map(|v| format!(" -> v{}", v)).unwrap_or_default());
        println!("Branches: {}; tags: {}", refs.branches.len(), refs.tags.len());
    }
    Ok(())
}

fn main() -> io::Result<()> {
let cli = Cli::parse();
    if !matches!(&cli.command, Commands::Doctor { .. }) && cli.repo.exists() && !cli.repo.join("repo.lock").exists() { tx::recover_if_dirty(&cli.repo)?; }
let r = Refs::load(&cli.repo).unwrap_or_else(|_| Refs {
head: "main".into(),
branches: Default::default(),
tags: Default::default(),
});
match cli.command {
Commands::Init => cmd_init(&cli.repo),
Commands::Add { paths } => staging::add(&cli.repo, &paths),
Commands::Rm { paths } => staging::remove(&cli.repo, &paths),
Commands::Reset { paths } => staging::reset(&cli.repo, &paths),
Commands::Commit { message } => staging::commit(&cli.repo, &message).map(|_| ()),
Commands::Restore { paths, staged } => staging::restore(&cli.repo, &paths, staged),
Commands::Snap { input, message, base } => {
let base_ver = match base {
Some(b) => Some(r.resolve(&b)?),
None => None,
};
match input {
Some(p) if p.is_dir() => dag::ingest_dir_dag(&cli.repo, &p, base_ver, &message).map(|_| ()),
Some(p) => ingest_stream(&cli.repo, File::open(p)?, base_ver, &message).map(|_| ()),
None => ingest_stream(&cli.repo, io::stdin(), base_ver, &message).map(|_| ()),
}
}
Commands::Stream { rev } => {
let v = r.resolve(&rev)?;
stream_to_writer(&cli.repo, v, &mut BufWriter::new(io::stdout().lock()))
}
Commands::Checkout { rev, output } => {
let v = r.resolve(&rev)?;
cmd_checkout(&cli.repo, &rev, v, &output)
}
Commands::Merge { source, strategy } => cmd_merge(&cli.repo, &r, &source, strategy.as_deref()),
Commands::Rebase { rev, onto } => cmd_rebase(&cli.repo, r.resolve(&rev)?, r.resolve(&onto)?),
Commands::Diff { rev1, rev2, name_only, name_status } => cmd_diff(&cli.repo, r.resolve(&rev1)?, r.resolve(&rev2)?, name_only, name_status),
Commands::Branch { name, switch } => refs::cmd_branch(&cli.repo, name, switch),
Commands::Tag { name, rev } => refs::cmd_tag(&cli.repo, name, rev),
Commands::Log { max_count, oneline } => refs::cmd_log(&cli.repo, max_count, oneline),
Commands::Status { short, porcelain } => git_cli::status(&cli.repo, short || porcelain),
Commands::Switch { branch, create } => git_cli::switch(&cli.repo, &branch, create),
Commands::Show { rev } => git_cli::show(&cli.repo, &rev),
Commands::RevParse { rev } => git_cli::rev_parse(&cli.repo, &rev),
Commands::LsTree { rev, recursive } => git_cli::ls_tree(&cli.repo, &rev, recursive),
Commands::CatFile { rev, path, offset, len } => git_cli::cat_file(&cli.repo, &rev, &path, offset, len),
Commands::Gc => cmd_gc(&cli.repo),
Commands::ImportGit { git_repo } => cmd_import_git(&cli.repo, &git_repo),
Commands::Push { remote, rev } => net::cmd_push(&cli.repo, &remote, r.resolve(&rev)?),
Commands::Pull { remote, version, jobs } => net::cmd_pull_parallel(&cli.repo, &remote, version, jobs),
Commands::Mount { rev, port } => vfs::cmd_mount(&cli.repo, &rev, port),
        Commands::Web { port } => web::cmd_web(&cli.repo, port),
Commands::Federate { action, peer, verify } => match action.as_str() {
            "add" => {
                let p = peer.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Peer path required for 'federate add'"))?;
                fed::add_peer(&cli.repo, &p)
            }
            "list" => fed::list_peers(&cli.repo),
            "sync" => fed::sync_federation(&cli.repo, verify),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "Unknown federate action: use add | list | sync")),
        },
        Commands::Serve => net::cmd_serve(&cli.repo),
        Commands::Doctor { deep } => cmd_doctor(&cli.repo, deep),
        Commands::Info => cmd_info(&cli.repo),
        Commands::Update { check, cargo } => update::run(check, cargo),
        Commands::Stats => stats::cmd_stats(&cli.repo),
        Commands::Read { rev, file, offset, len } => {
            let v = r.resolve(&rev)?;
            let mut desc = Vec::new();
            stream_to_writer(&cli.repo, v, &mut desc)?;
            if desc.len() == 40 && &desc[..8] == dag::DAG_MAGIC {
                let mut rh = [0u8; 32];
                rh.copy_from_slice(&desc[8..40]);
                dag::read_virtual_file(&cli.repo, &rh, &file, offset, len, &mut BufWriter::new(io::stdout().lock()))?;
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidInput, "Virtual read requires a Merkle DAG directory epoch"))
            }
        }
}
}


































































