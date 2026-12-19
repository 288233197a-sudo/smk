use crate::smask::{CasEntry, Smask};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

fn write_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn parse_remote(remote: &str) -> io::Result<(&str, &str)> {
    remote.split_once(':').ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Remote must be formatted as user@host:/path/to/repo")
    })
}

fn check_ssh_exit(mut child: std::process::Child) -> io::Result<()> {
    let mut err_msg = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut err_msg);
    }
    let status = child.wait()?;
    if !status.success() {
        let detail = if err_msg.trim().is_empty() {
            format!("SSH exited with status {}", status)
        } else {
            format!("SSH error: {}", err_msg.trim())
        };
        return Err(io::Error::new(io::ErrorKind::Other, detail));
    }
    Ok(())
}

fn append_index_entry(repo: &Path, hash: &[u8; 32], entry: CasEntry) -> io::Result<()> {
    let mut f = OpenOptions::new().create(true).append(true).open(repo.join("cas.idx"))?;
    f.write_all(hash)?;
    f.write_all(&entry.offset.to_le_bytes())?;
    f.write_all(&entry.len.to_le_bytes())?;
    f.flush()
}

pub fn cmd_push(repo: &Path, remote: &str, version: u32) -> io::Result<()> {
    let (host, r_path) = parse_remote(remote)?;
    let mask_bytes = fs::read(crate::mask_path(repo, version))?;
    let smask = Smask::from_bytes(&mask_bytes)?;
    let mmap = crate::map_pack(repo)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Local cas.pack is empty"))?;

    let mut child = Command::new("ssh")
        .arg(host)
        .args(["smk", "--repo", r_path, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut sin = BufWriter::new(child.stdin.take().unwrap());
    let mut sout = BufReader::new(child.stdout.take().unwrap());

    sin.write_all(b"PUSH")?;
    write_u32(&mut sin, version)?;
    write_u32(&mut sin, mask_bytes.len() as u32)?;
    sin.write_all(&mask_bytes)?;

    write_u32(&mut sin, smask.dict.len() as u32)?;
    for (h, _) in &smask.dict {
        sin.write_all(h)?;
    }
    sin.flush()?;

    let mut missing = HashSet::new();
    let missing_cnt = read_u32(&mut sout)?;
    for _ in 0..missing_cnt {
        let mut h = [0u8; 32];
        sout.read_exact(&mut h)?;
        missing.insert(h);
    }

    let mut sent_bytes = 0u64;
    for (h, entry) in &smask.dict {
        if missing.contains(h) {
            let dec = crate::read_cas_verified(&mmap, *entry, h)?;
            write_u32(&mut sin, dec.len() as u32)?;
            sin.write_all(&dec)?;
            sent_bytes += dec.len() as u64;
        }
    }
    sin.flush()?;

    let mut ack = [0u8; 2];
    if sout.read_exact(&mut ack).is_err() || &ack != b"OK" {
        let _ = check_ssh_exit(child);
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Remote failed to acknowledge PUSH"));
    }
    drop(sin);
    drop(sout);
    check_ssh_exit(child)?;

    eprintln!(
        "[smk] pushed v{} -> {} | transferred {} chunks ({} B) | skipped {} existing",
        version,
        remote,
        missing.len(),
        sent_bytes,
        smask.dict.len() - missing.len()
    );
    Ok(())
}

fn pull_chunk_batch(
    host: &str,
    r_path: &str,
    version: u32,
    hashes: &[[u8; 32]],
    sink: &Arc<Mutex<(std::fs::File, u64, HashMap<[u8; 32], CasEntry>, u64)>>,
    repo: &Path,
) -> io::Result<()> {
    if hashes.is_empty() {
        return Ok(());
    }
    let mut child = Command::new("ssh")
        .arg(host)
        .args(["smk", "--repo", r_path, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut sin = BufWriter::new(child.stdin.take().unwrap());
    let mut sout = BufReader::new(child.stdout.take().unwrap());

    sin.write_all(b"PULL")?;
    write_u32(&mut sin, version)?;
    sin.flush()?;

    let mask_len = read_u32(&mut sout)? as usize;
    if mask_len == 0 {
        drop(sin);
        drop(sout);
        let _ = check_ssh_exit(child);
        return Err(io::Error::new(io::ErrorKind::NotFound, "Revision not found on remote"));
    }
    io::copy(&mut sout.by_ref().take(mask_len as u64), &mut io::sink())?;

    write_u32(&mut sin, hashes.len() as u32)?;
    for h in hashes {
        sin.write_all(h)?;
    }
    sin.flush()?;

    for h in hashes {
        let len = read_u32(&mut sout)? as usize;
        let mut buf = vec![0u8; len];
        sout.read_exact(&mut buf)?;
        if Sha256::digest(&buf).as_slice() != h {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch on pulled chunk"));
        }

        // Resumable Sync: commit each verified chunk immediately to cas.pack and cas.idx
        let mut guard = sink.lock().unwrap();
        let offset = guard.1;
        guard.0.write_all(&buf)?;
        guard.0.flush()?;
        let entry = CasEntry { offset, len: len as u32 };
        guard.1 += len as u64;
        guard.2.insert(*h, entry);
        guard.3 += len as u64;
        if guard.2.len() % 32 == 0 { guard.0.sync_all()?; crate::save_index(repo, &guard.2)?; }
    }

    drop(sin);
    drop(sout);
    check_ssh_exit(child)
}

pub fn cmd_pull_parallel(repo: &Path, remote: &str, version: u32, jobs: usize) -> io::Result<()> {
    let (host, r_path) = parse_remote(remote)?;
    let index = crate::load_index(repo)?;

    // 1. Fetch manifest first
    let mut child = Command::new("ssh")
        .arg(host)
        .args(["smk", "--repo", r_path, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut sin = BufWriter::new(child.stdin.take().unwrap());
    let mut sout = BufReader::new(child.stdout.take().unwrap());

    sin.write_all(b"PULL")?;
    write_u32(&mut sin, version)?;
    sin.flush()?;

    let mask_len = read_u32(&mut sout)? as usize;
    if mask_len == 0 {
        drop(sin);
        drop(sout);
        let _ = check_ssh_exit(child);
        return Err(io::Error::new(io::ErrorKind::NotFound, "Revision not found on remote"));
    }
    let mut mask_bytes = vec![0u8; mask_len];
    sout.read_exact(&mut mask_bytes)?;
    write_u32(&mut sin, 0)?;
    sin.flush()?;
    drop(sin);
    drop(sout);
    check_ssh_exit(child)?;

    let mut smask = Smask::from_bytes(&mask_bytes)?;
    let needed: Vec<[u8; 32]> = smask
        .dict
        .iter()
        .filter(|(h, _)| !index.contains_key(h))
        .map(|(h, _)| *h)
        .collect();

    let workers = jobs.max(1).min(needed.len().max(1));
    let pack = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
    let pack_offset = pack.metadata()?.len();
    let sink = Arc::new(Mutex::new((pack, pack_offset, index, 0u64)));

    if !needed.is_empty() {
        let chunk_size = (needed.len() + workers - 1) / workers;
        let mut handles = Vec::new();
        for batch in needed.chunks(chunk_size) {
            let b_owned = batch.to_vec();
            let h_str = host.to_string();
            let p_str = r_path.to_string();
            let sink_c = Arc::clone(&sink);
            let repo_c = repo.to_path_buf();
            handles.push(std::thread::spawn(move || {
                pull_chunk_batch(&h_str, &p_str, version, &b_owned, &sink_c, &repo_c)
            }));
        }
        for handle in handles {
            handle.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Pull worker panicked"))??;
        }
    }

    let guard = sink.lock().unwrap();
    guard.0.sync_all()?;
    crate::save_index(repo, &guard.2)?;
    for (h, e) in &mut smask.dict {
        if let Some(&upd) = guard.2.get(h) {
            *e = upd;
        }
    }
    crate::tx::atomic_write(&crate::mask_path(repo, version), &smask.to_bytes())?;

    eprintln!(
        "[smk] parallel pull ({} workers) v{} <- {} | received {} new chunks ({} B)",
        workers,
        version,
        remote,
        needed.len(),
        guard.3
    );
    Ok(())
}

pub fn cmd_serve(repo: &Path) -> io::Result<()> {
    let mut sin = BufReader::new(io::stdin().lock());
    let mut sout = BufWriter::new(io::stdout().lock());
    let mut cmd = [0u8; 4];
    sin.read_exact(&mut cmd)?;

    match &cmd {
        b"PUSH" => {
            let tx = crate::tx::TxGuard::begin(repo)?;
            let version = read_u32(&mut sin)?;
            let mlen = read_u32(&mut sin)? as usize;
            let mut mask_bytes = vec![0u8; mlen];
            sin.read_exact(&mut mask_bytes)?;
            let mut smask = Smask::from_bytes(&mask_bytes)?;

            let dcnt = read_u32(&mut sin)? as usize;
            let mut index = crate::load_index(repo)?;
            let mut missing = Vec::new();
            for _ in 0..dcnt {
                let mut h = [0u8; 32];
                sin.read_exact(&mut h)?;
                if !index.contains_key(&h) {
                    missing.push(h);
                }
            }

            write_u32(&mut sout, missing.len() as u32)?;
            for h in &missing {
                sout.write_all(h)?;
            }
            sout.flush()?;

            let mut pack = BufWriter::new(OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?);
            let mut pack_offset = fs::metadata(repo.join("cas.pack"))?.len();
            for expected_h in missing {
                let len = read_u32(&mut sin)? as usize;
                let mut chunk = vec![0u8; len];
                sin.read_exact(&mut chunk)?;
                if Sha256::digest(&chunk).as_slice() != &expected_h {return Err(io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch on pushed chunk"));
}
pack.write_all(&chunk)?;
let entry = CasEntry { offset: pack_offset, len: len as u32 };
index.insert(expected_h, entry);
append_index_entry(repo, &expected_h, entry)?;
pack_offset += len as u64;
}
pack.flush()?;
drop(pack);
for (h, e) in &mut smask.dict {
if let Some(&upd) = index.get(h) {
*e = upd;
}
}
crate::tx::atomic_write(&crate::mask_path(repo, version), &smask.to_bytes())?;
tx.commit()?;
sout.write_all(b"OK")?;
sout.flush()
}
b"PULL" => {
let version = read_u32(&mut sin)?;
let mpath = crate::mask_path(repo, version);
if !mpath.exists() {
write_u32(&mut sout, 0)?;
return sout.flush();
}
let mask_bytes = fs::read(&mpath)?;
let smask = Smask::from_bytes(&mask_bytes)?;
write_u32(&mut sout, mask_bytes.len() as u32)?;
sout.write_all(&mask_bytes)?;
sout.flush()?;
let req_cnt = read_u32(&mut sin)? as usize;
if req_cnt > 0 {
let mmap_opt = crate::map_pack(repo)?;
let dict_map: HashMap<[u8; 32], CasEntry> = smask.dict.into_iter().collect();
for _ in 0..req_cnt {
let mut h = [0u8; 32];
sin.read_exact(&mut h)?;
let entry = dict_map.get(&h).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Requested chunk missing"))?;
let mmap = mmap_opt.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
let raw = crate::slice_entry(mmap, *entry)?;
let dec = crate::decode_cas_bytes(raw, (entry.len & crate::COMPRESSED_FLAG) != 0)?;
write_u32(&mut sout, dec.len() as u32)?;
sout.write_all(&dec)?;
}
sout.flush()?;
}
Ok(())
}
_ => Err(io::Error::new(io::ErrorKind::InvalidData, "Unknown protocol command")),
}
}







