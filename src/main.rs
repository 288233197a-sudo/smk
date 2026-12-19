mod delta;
mod merge;
mod net;
mod refs;
mod smask;
mod tree;
mod web;

use clap::{Parser, Subcommand};
use delta::{apply_delta, encode_delta, similarity_score, similarity_sketch};
use memmap2::Mmap;
use refs::{append_meta, Refs};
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
    version = "0.2.1",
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
    Init,
    Snap {
        input: Option<PathBuf>,
        #[arg(short, long, default_value = "snapshot")]
        message: String,
        #[arg(long)]
        base: Option<String>,
    },
    Stream {
        #[arg(default_value = "HEAD")]
        rev: String,
    },
    Checkout {
        rev: String,
        output: PathBuf,
    },
    Merge {
        source: String,
        #[arg(long, help = "Conflict resolution strategy: ours | theirs")]
        strategy: Option<String>,
    },
    Rebase {
        rev: String,
        #[arg(long)]
        onto: String,
    },
    Diff {
        rev1: String,
        rev2: String,
    },
    Branch {
        name: Option<String>,
        #[arg(short, long)]
        switch: bool,
    },
    Tag {
        name: Option<String>,
        rev: Option<String>,
    },
    Log,
    Gc,
    ImportGit {
        git_repo: PathBuf,
    },
    Push {
        remote: String,
        #[arg(default_value = "HEAD")]
        rev: String,
    },
    Pull {
        remote: String,
        version: u32,
    },
    Web {
        #[arg(short, long, default_value_t = 3000)]
        port: u16,
    },
    #[command(hide = true)]
    Serve,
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

struct FastCdc<R: Read> {
    reader: BufReader<R>,
    gear: [u64; 256],
    buf: Vec<u8>,
    eof: bool,
}

impl<R: Read> FastCdc<R> {
    fn new(reader: R) -> Self {
        Self {
            reader: BufReader::with_capacity(MAX_CHUNK * 2, reader),
            gear: build_gear_table(),
            buf: Vec::with_capacity(MAX_CHUNK),
            eof: false,
        }
    }

    fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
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

#[inline]
pub fn slice_entry<'a>(mmap: &'a Mmap, entry: CasEntry) -> io::Result<&'a [u8]> {
    let start = entry.offset as usize;
    let end = start + entry.len as usize;
    mmap.get(start..end)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "CAS offset out of bounds"))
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
    let mut f = BufWriter::new(File::create(repo.join("cas.idx"))?);
    for (h, e) in index {
        f.write_all(h)?;
        f.write_all(&e.offset.to_le_bytes())?;
        f.write_all(&e.len.to_le_bytes())?;
    }
    f.flush()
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
    let mut index = load_index(repo)?;
    let mut r = Refs::load(repo)?;
    let versions = get_versions(repo)?;
    let epoch_id = versions.last().copied().unwrap_or(0) + 1;
    let base_id = base.unwrap_or_else(|| r.branches.get(&r.head).copied().unwrap_or(0));

    let existing_mmap = map_pack(repo)?;
    let mut base_candidates: Vec<([u8; 32], CasEntry, u64)> = Vec::new();
    let mut base_hashes_set: HashSet<[u8; 32]> = HashSet::new();

    if base_id > 0 && mask_path(repo, base_id).exists() {
        let base_m = Smask::from_file(&mask_path(repo, base_id))?;
        if let Some(ref mmap) = existing_mmap {
            for (h, entry) in base_m.dict {
                base_hashes_set.insert(h);
                let slice = slice_entry(mmap, entry)?;
                base_candidates.push((h, entry, similarity_sketch(slice)));
            }
        }
    }

    let mut cdc = FastCdc::new(reader);
    let mut full_hasher = Sha256::new();
    let mut dict_map: HashMap<[u8; 32], u32> = HashMap::new();
    let mut dict_list: Vec<([u8; 32], CasEntry)> = Vec::new();
    let mut referenced_bases: HashSet<[u8; 32]> = HashSet::new();
    let mut instructions: Vec<Inst> = Vec::new();

    // True O(1) RAM: stream new chunks directly to cas.pack on disk via BufWriter
    let pack_file = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
    let mut pack_offset = pack_file.metadata()?.len();
    let mut pack_writer = BufWriter::with_capacity(MAX_CHUNK * 2, pack_file);
    let (mut new_b, mut dedup_b, mut patch_count, mut patch_bytes) = (0u64, 0u64, 0usize, 0usize);

    while let Some(chunk) = cdc.next_chunk()? {
        full_hasher.update(&chunk);
        let hash: [u8; 32] = Sha256::digest(&chunk).into();

        if let Some(&existing) = index.get(&hash) {
            dedup_b += chunk.len() as u64;
            referenced_bases.insert(hash);
            let idx = *dict_map.entry(hash).or_insert_with(|| {
                let i = dict_list.len() as u32;
                dict_list.push((hash, existing));
                i
            });
            instructions.push(Inst::Keep(idx));
            continue;
        }

        let chunk_sketch = similarity_sketch(&chunk);
        let mut best_patch: Option<([u8; 32], CasEntry, Vec<u8>)> = None;

        if let Some(ref mmap) = existing_mmap {
            for (b_hash, b_entry, b_sketch) in &base_candidates {
                if similarity_score(chunk_sketch, *b_sketch) >= 48 {
                    let b_slice = slice_entry(mmap, *b_entry)?;
                    let delta = encode_delta(b_slice, &chunk);
                    if delta.len() * 2 < chunk.len() {
                        if best_patch.as_ref().map_or(true, |(_, _, d)| delta.len() < d.len()) {
                            best_patch = Some((*b_hash, *b_entry, delta));
                        }
                    }
                }
            }
        }

        if let Some((b_hash, b_entry, delta)) = best_patch {
            referenced_bases.insert(b_hash);
            patch_count += 1;
            patch_bytes += delta.len();
            dedup_b += chunk.len().saturating_sub(delta.len()) as u64;

            let base_idx = *dict_map.entry(b_hash).or_insert_with(|| {
                let i = dict_list.len() as u32;
                dict_list.push((b_hash, b_entry));
                i
            });
            instructions.push(Inst::Patch { base_idx, delta });
            continue;
        }

        let entry = CasEntry {
            offset: pack_offset,
            len: chunk.len() as u32,
        };
        pack_offset += chunk.len() as u64;
        pack_writer.write_all(&chunk)?;
        index.insert(hash, entry);
        new_b += chunk.len() as u64;
        referenced_bases.insert(hash);

        let idx = *dict_map.entry(hash).or_insert_with(|| {
            let i = dict_list.len() as u32;
            dict_list.push((hash, entry));
            i
        });
        instructions.push(Inst::Keep(idx));
    }

    pack_writer.flush()?;
    drop(pack_writer);
    drop(existing_mmap);

 save_index(repo, &index)?;
let drops: Vec<[u8; 32]> = base_hashes_set
.into_iter()
.filter(|h| !referenced_bases.contains(h))
.collect();
let smask = Smask {
epoch_id,
base_epoch_id: base_id,
target_sha256: full_hasher.finalize().into(),
dict: dict_list,
instructions,
drops,
};
let bytes = smask.to_bytes();
fs::write(mask_path(repo, epoch_id), &bytes)?;
let cur_branch = r.head.clone();
r.branches.insert(cur_branch.clone(), epoch_id);
r.save(repo)?;
append_meta(repo, epoch_id, &cur_branch, message)?;
eprintln!(
"[smk] [{}] v{} | mask: {} B | new: {} B | patch: {} ({} B) | dedup: {} B",
cur_branch, epoch_id, bytes.len(), new_b, patch_count, patch_bytes, dedup_b
);
Ok(epoch_id)
}
pub fn stream_to_writer<W: Write>(repo: &Path, version: u32, writer: &mut W) -> io::Result<()> {
let smask = Smask::from_file(&mask_path(repo, version))?;
let mmap_opt = map_pack(repo)?;
let mut hasher = Sha256::new();
let mut patch_out = Vec::with_capacity(MAX_CHUNK);
for inst in smask.instructions {
let mmap = mmap_opt
.as_ref()
.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
match inst {
Inst::Keep(idx) => {
let (expected_h, entry) = smask.dict[idx as usize];
let slice = slice_entry(mmap, entry)?;
if Sha256::digest(slice).as_slice() != expected_h {
return Err(io::Error::new(io::ErrorKind::InvalidData, "Corrupted chunk in CAS"));
}
hasher.update(slice);
writer.write_all(slice)?;
}
Inst::Patch { base_idx, delta } => {
let (expected_h, entry) = smask.dict[base_idx as usize];
let base_slice = slice_entry(mmap, entry)?;
if Sha256::digest(base_slice).as_slice() != expected_h {
return Err(io::Error::new(io::ErrorKind::InvalidData, "Corrupted base chunk for PATCH"));
}
apply_delta(base_slice, delta.as_slice(), &mut patch_out)
.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
hasher.update(&patch_out);
writer.write_all(&patch_out)?;
}
}
}
writer.flush()?;
if hasher.finalize().as_slice() != smask.target_sha256 {
return Err(io::Error::new(io::ErrorKind::InvalidData, "Target stream SHA-256 mismatch"));
}
Ok(())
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
if &magic == tree::TREE_MAGIC {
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
pub fn cmd_merge(repo: &Path, r: &Refs, source: &str, strategy: Option<&str>) -> io::Result<()> {
let ours_ver = r.resolve("HEAD")?;
let theirs_ver = r.resolve(source)?;
let (mut r1, mut w1) = io::pipe()?;
let (mut r2, mut w2) = io::pipe()?;
let (mut r_out, mut w_out) = io::pipe()?;
let repo1 = repo.to_path_buf();
let repo2 = repo.to_path_buf();
let src_label = source.to_string();
let strat_owned = strategy.map(|s| s.to_string());
let t1 = std::thread::spawn(move || -> io::Result<()> {
stream_to_writer(&repo1, ours_ver, &mut BufWriter::new(&mut w1))
});
let t2 = std::thread::spawn(move || -> io::Result<()> {
stream_to_writer(&repo2, theirs_ver, &mut BufWriter::new(&mut w2))
});
let t_merge = std::thread::spawn(move || -> io::Result<usize> {
let mut bw = BufWriter::new(&mut w_out);
merge::merge_streams_streaming(&mut r1, &mut r2, &src_label, strat_owned.as_deref(), &mut bw)
});
let msg = format!("merge '{}' (v{}) into {}", source, theirs_ver, r.head);
ingest_stream(repo, r_out, Some(ours_ver), &msg)?;
t1.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Merge stream 1 failed"))??;
t2.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Merge stream 2 failed"))??;
let conflicts = t_merge
.join()
.map_err(|_| io::Error::new(io::ErrorKind::Other, "Merge worker panicked"))??;
if conflicts > 0 {
eprintln!("[smk] warning: {} conflict(s) saved as '*.conflict.{}'", conflicts, source);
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
fn cmd_diff(repo: &Path, v1: u32, v2: u32) -> io::Result<()> {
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
fs::rename(&tmp_path, repo.join("cas.pack"))?;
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
fn main() -> io::Result<()> {
let cli = Cli::parse();
let r = Refs::load(&cli.repo).unwrap_or_else(|_| Refs {
head: "main".into(),
branches: Default::default(),
tags: Default::default(),
});
match cli.command {
Commands::Init => cmd_init(&cli.repo),
Commands::Snap { input, message, base } => {
let base_ver = match base {
Some(b) => Some(r.resolve(&b)?),
None => None,
};
match input {
Some(p) if p.is_dir() => {
let (pipe_r, mut pipe_w) = io::pipe()?;
let dir_path = p.clone();
let feeder = std::thread::spawn(move || -> io::Result<()> {
let mut bw = BufWriter::new(&mut pipe_w);
tree::stream_dir(&dir_path, &mut bw)
});
let res = ingest_stream(&cli.repo, pipe_r, base_ver, &message);
feeder
.join()
.map_err(|_| io::Error::new(io::ErrorKind::Other, "Directory stream failed"))??;res.map(|_| ())
}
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
Commands::Diff { rev1, rev2 } => cmd_diff(&cli.repo, r.resolve(&rev1)?, r.resolve(&rev2)?),
Commands::Branch { name, switch } => refs::cmd_branch(&cli.repo, name, switch),
Commands::Tag { name, rev } => refs::cmd_tag(&cli.repo, name, rev),
Commands::Log => refs::cmd_log(&cli.repo),
Commands::Gc => cmd_gc(&cli.repo),
Commands::ImportGit { git_repo } => cmd_import_git(&cli.repo, &git_repo),
Commands::Push { remote, rev } => net::cmd_push(&cli.repo, &remote, r.resolve(&rev)?),
Commands::Pull { remote, version } => net::cmd_pull(&cli.repo, &remote, version),
Commands::Web { port } => web::cmd_web(&cli.repo, port),
Commands::Serve => net::cmd_serve(&cli.repo),
}
}


