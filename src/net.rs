use crate::smask::{CasEntry, Smask};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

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
            let slice = crate::slice_entry(&mmap, *entry)?;
            write_u32(&mut sin, slice.len() as u32)?;
            sin.write_all(slice)?;
            sent_bytes += slice.len() as u64;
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

pub fn cmd_pull(repo: &Path, remote: &str, version: u32) -> io::Result<()> {
    let (host, r_path) = parse_remote(remote)?;
    let mut index = crate::load_index(repo)?;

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
    let mut smask = Smask::from_bytes(&mask_bytes)?;

    let needed: Vec<[u8; 32]> = smask
        .dict
        .iter()
        .filter(|(h, _)| !index.contains_key(h))
        .map(|(h, _)| *h)
        .collect();

    write_u32(&mut sin, needed.len() as u32)?;
    for h in &needed {
        sin.write_all(h)?;
    }
    sin.flush()?;

    let mut pack = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
    let mut pack_offset = pack.metadata()?.len();
    let mut recv_bytes = 0u64;

    for h in &needed {
        let len = read_u32(&mut sout)? as usize;
        let mut buf = vec![0u8; len];
        sout.read_exact(&mut buf)?;
        if Sha256::digest(&buf).as_slice() != h {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch on pulled chunk"));
        }
        pack.write_all(&buf)?;
        index.insert(*h, CasEntry { offset: pack_offset, len: len as u32 });
        pack_offset += len as u64;
        recv_bytes += len as u64;
    }
    pack.flush()?;

    for (h, entry) in &mut smask.dict {
        if let Some(&loc) = index.get(h) {
            *entry = loc;
        }
    }

    crate::save_index(repo, &index)?;
    fs::create_dir_all(repo.join("masks"))?;
    fs::write(crate::mask_path(repo, version), smask.to_bytes())?;

    drop(sin);
    drop(sout);
    check_ssh_exit(child)?;

    eprintln!(
        "[smk] pulled v{} <- {} | received {} new chunks ({} B)",
        version,
        remote,
        needed.len(),
        recv_bytes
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
            let version = read_u32(&mut sin)?;
            let mask_len = read_u32(&mut sin)? as usize;
            let mut mask_bytes = vec![0u8; mask_len];
            sin.read_exact(&mut mask_bytes)?;
            let mut smask = Smask::from_bytes(&mask_bytes)?;

            let mut index = crate::load_index(repo)?;
            let total = read_u32(&mut sin)?;
            let mut missing = Vec::new();
            for _ in 0..total {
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

            let mut pack = OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?;
            let mut pack_offset = pack.metadata()?.len();

            for h in &missing {
                let len = read_u32(&mut sin)? as usize;
                let mut buf = vec![0u8; len];
                sin.read_exact(&mut buf)?;
                if Sha256::digest(&buf).as_slice() != h {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch on pushed chunk"));
                }
                pack.write_all(&buf)?;
                index.insert(*h, CasEntry { offset: pack_offset, len: len as u32 });
                pack_offset += len as u64;
            }
            pack.flush()?;

            for (h, entry) in &mut smask.dict {
                if let Some(&loc) = index.get(h) {
                    *entry = loc;
                }
            }
            crate::save_index(repo, &index)?;
            fs::create_dir_all(repo.join("masks"))?;
            fs::write(crate::mask_path(repo, version), smask.to_bytes())?;

            sout.write_all(b"OK")?;
            sout.flush()?;
        }
        b"PULL" => {
            let version = read_u32(&mut sin)?;
            let m_path = crate::mask_path(repo, version);
            if !m_path.exists() {
                write_u32(&mut sout, 0)?;
                return sout.flush();
            }
            let mask_bytes = fs::read(m_path)?;
            write_u32(&mut sout, mask_bytes.len() as u32)?;
            sout.write_all(&mask_bytes)?;
            sout.flush()?;

            let needed_cnt = read_u32(&mut sin)?;
            let index = crate::load_index(repo)?;
            let mmap_opt = crate::map_pack(repo)?;

            for _ in 0..needed_cnt {
                let mut h = [0u8; 32];
                sin.read_exact(&mut h)?;
                let entry = index
                    .get(&h)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Requested chunk missing in CAS"))?;
                let mmap = mmap_opt
                    .as_ref()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
                let slice = crate::slice_entry(mmap, *entry)?;
                write_u32(&mut sout, slice.len() as u32)?;
                sout.write_all(slice)?;
            }
            sout.flush()?;
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Unknown protocol command")),
    }
    Ok(())
}
