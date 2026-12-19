use crate::smask::{CasEntry, Smask};
use memmap2::Mmap;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

// Коды команд протокола поверх SSH stdin/stdout
const CMD_HAVE: u8 = 0x01;
const CMD_PUSH: u8 = 0x02;
const CMD_PULL: u8 = 0x03;
const CMD_QUIT: u8 = 0xFF;

// Разбор строки вида "user@host:/path/to/repo"
fn parse_remote(remote: &str) -> io::Result<(&str, &str)> {
    remote.split_once(':').ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Remote must be formatted as user@host:/path/to/repo")
    })
}

// Серверная часть: вызывается автоматически на удалённой машине через `ssh ... smk serve`
pub fn cmd_serve(repo: &Path) -> io::Result<()> {
    let mut stdin = BufReader::new(io::stdin().lock());
    let mut stdout = BufWriter::new(io::stdout().lock());

    loop {
        let mut cmd = [0u8; 1];
        if stdin.read_exact(&mut cmd).is_err() {
            break;
        }
        match cmd[0] {
            CMD_QUIT => break,
            CMD_HAVE => {
                let mut count_b = [0u8; 4];
                stdin.read_exact(&mut count_b)?;
                let count = u32::from_le_bytes(count_b) as usize;
                let index = crate::load_index(repo)?;

                let mut reply = Vec::with_capacity(count);
                let mut hash = [0u8; 32];
                for _ in 0..count {
                    stdin.read_exact(&mut hash)?;
                    reply.push(if index.contains_key(&hash) { 0 } else { 1 });
                }
                stdout.write_all(&reply)?;
                stdout.flush()?;
            }
            CMD_PUSH => {
                let mut ver_b = [0u8; 4];
                let mut mask_len_b = [0u8; 4];
                let mut chunk_cnt_b = [0u8; 4];
                stdin.read_exact(&mut ver_b)?;
                stdin.read_exact(&mut mask_len_b)?;
                stdin.read_exact(&mut chunk_cnt_b)?;

                let version = u32::from_le_bytes(ver_b);
                let mask_len = u32::from_le_bytes(mask_len_b) as usize;
                let chunk_cnt = u32::from_le_bytes(chunk_cnt_b) as usize;

                let mut mask_bytes = vec![0u8; mask_len];
                stdin.read_exact(&mut mask_bytes)?;

                let mut index = crate::load_index(repo)?;
                let mut pack = OpenOptions::new().append(true).open(repo.join("cas.pack"))?;
                let mut offset = pack.metadata()?.len();

                for _ in 0..chunk_cnt {
                    let mut len_b = [0u8; 4];
                    stdin.read_exact(&mut len_b)?;
                    let len = u32::from_le_bytes(len_b) as usize;
                    let mut data = vec![0u8; len];
                    stdin.read_exact(&mut data)?;

                    let hash: [u8; 32] = Sha256::digest(&data).into();
                    if !index.contains_key(&hash) {
                        pack.write_all(&data)?;
                        index.insert(hash, CasEntry { offset, len: len as u32 });
                        offset += len as u64;
                    }
                }
                pack.flush()?;
                crate::save_index(repo, &index)?;

                // Пересчитываем смещения в словаре полученного .smask под локальный cas.pack сервера
                let tmp_path = repo.join("masks").join(format!("v{}.smask.tmp", version));
                fs::write(&tmp_path, &mask_bytes)?;
                let mut smask = Smask::from_file(&tmp_path)?;
                for (h, entry) in &mut smask.dict {
                    if let Some(&srv_entry) = index.get(h) {
                        *entry = srv_entry;
                    }
                }
                fs::write(crate::mask_path(repo, version), smask.to_bytes())?;
                fs::remove_file(tmp_path)?;

                stdout.write_all(&[0x00])?; // ACK
                stdout.flush()?;
            }
            CMD_PULL => {
                let mut ver_b = [0u8; 4];
                let mut have_cnt_b = [0u8; 4];
                stdin.read_exact(&mut ver_b)?;
                stdin.read_exact(&mut have_cnt_b)?;
                let version = u32::from_le_bytes(ver_b);
                let have_cnt = u32::from_le_bytes(have_cnt_b) as usize;

                let mut client_have = std::collections::HashSet::with_capacity(have_cnt);
                let mut h = [0u8; 32];
                for _ in 0..have_cnt {
                    stdin.read_exact(&mut h)?;
                    client_have.insert(h);
                }

                let m_path = crate::mask_path(repo, version);
                if !m_path.exists() {
                    stdout.write_all(&[0xFF])?; // NOT FOUND
                    stdout.flush()?;
                    continue;
                }
                stdout.write_all(&[0x00])?; // OK
                let mask_bytes = fs::read(&m_path)?;
                let smask = Smask::from_file(&m_path)?;

                let missing: Vec<CasEntry> = smask
                    .dict
                    .iter()
                    .filter(|(hash, _)| !client_have.contains(hash))
                    .map(|(_, entry)| *entry)
                    .collect();

                stdout.write_all(&(mask_bytes.len() as u32).to_le_bytes())?;
                stdout.write_all(&(missing.len() as u32).to_le_bytes())?;
                stdout.write_all(&mask_bytes)?;

                if let Some(mmap) = crate::map_pack(repo)? {
                    for entry in missing {
                        let slice = crate::slice_entry(&mmap, entry)?;
                        stdout.write_all(&entry.len.to_le_bytes())?;
                        stdout.write_all(slice)?;
                    }
                }
                stdout.flush()?;
            }
            _ => break,
        }
    }
    Ok(())
}

// Клиент: отправка версии vN на удалённый сервер по SSH
pub fn cmd_push(repo: &Path, remote: &str, version: u32) -> io::Result<()> {
    let (host, remote_repo) = parse_remote(remote)?;
    let m_path = crate::mask_path(repo, version);
    let mask_bytes = fs::read(&m_path)?;
    let smask = Smask::from_file(&m_path)?;

    let mut child = Command::new("ssh")
        .args([host, "smk", "--repo", remote_repo, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let mut srv_in = BufWriter::new(child.stdin.take().unwrap());
    let mut srv_out = BufReader::new(child.stdout.take().unwrap());

    // 1. Спрашиваем, каких чанков нет на сервере
    srv_in.write_all(&[CMD_HAVE])?;
    srv_in.write_all(&(smask.dict.len() as u32).to_le_bytes())?;
    for (hash, _) in &smask.dict {
        srv_in.write_all(hash)?;
    }
    srv_in.flush()?;

    let mut need_flags = vec![0u8; smask.dict.len()];
    srv_out.read_exact(&mut need_flags)?;

    let to_send: Vec<CasEntry> = smask
        .dict
        .iter()
        .zip(need_flags.iter())
        .filter(|(_, &need)| need == 1)
        .map(|((_, entry), _)| *entry)
        .collect();

    // 2. Отправляем .smask и только недостающие чанки (Zero-Copy из mmap)
    srv_in.write_all(&[CMD_PUSH])?;
    srv_in.write_all(&version.to_le_bytes())?;
    srv_in.write_all(&(mask_bytes.len() as u32).to_le_bytes())?;
    srv_in.write_all(&(to_send.len() as u32).to_le_bytes())?;
    srv_in.write_all(&mask_bytes)?;

    let mut sent_bytes = 0u64;
    if !to_send.is_empty() {
        let mmap: Mmap = crate::map_pack(repo)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "Local cas.pack is empty")
        })?;
        for entry in &to_send {
            let slice = crate::slice_entry(&mmap, *entry)?;
            srv_in.write_all(&entry.len.to_le_bytes())?;
            srv_in.write_all(slice)?;
            sent_bytes += entry.len as u64;
        }
    }
    srv_in.flush()?;

    let mut ack = [0u8; 1];
    srv_out.read_exact(&mut ack)?;
    srv_in.write_all(&[CMD_QUIT])?;
    srv_in.flush()?;
    child.wait()?;

    eprintln!(
        "[smk] pushed v{} -> {} | transferred {} chunks ({} B) | skipped {} existing",
        version,
        remote,
        to_send.len(),
        sent_bytes,
        smask.dict.len() - to_send.len()
    );
    Ok(())
}

// Клиент: скачивание версии vN с удалённого сервера по SSH
pub fn cmd_pull(repo: &Path, remote: &str, version: u32) -> io::Result<()> {
    let (host, remote_repo) = parse_remote(remote)?;
    let mut index = crate::load_index(repo)?;

    let mut child = Command::new("ssh")
        .args([host, "smk", "--repo", remote_repo, "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let mut srv_in = BufWriter::new(child.stdin.take().unwrap());
    let mut srv_out = BufReader::new(child.stdout.take().unwrap());

    srv_in.write_all(&[CMD_PULL])?;
    srv_in.write_all(&version.to_le_bytes())?;
    srv_in.write_all(&(index.len() as u32).to_le_bytes())?;
    for hash in index.keys() {
        srv_in.write_all(hash)?;
    }
    srv_in.flush()?;

    let mut status = [0u8; 1];
    srv_out.read_exact(&mut status)?;
    if status[0] != 0x00 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "Revision not found on remote"));
    }

    let mut mask_len_b = [0u8; 4];
    let mut chunk_cnt_b = [0u8; 4];
    srv_out.read_exact(&mut mask_len_b)?;
    srv_out.read_exact(&mut chunk_cnt_b)?;
    let mask_len = u32::from_le_bytes(mask_len_b) as usize;
    let chunk_cnt = u32::from_le_bytes(chunk_cnt_b) as usize;

    let mut mask_bytes = vec![0u8; mask_len];
    srv_out.read_exact(&mut mask_bytes)?;

    let mut pack = OpenOptions::new().append(true).open(repo.join("cas.pack"))?;
    let mut offset = pack.metadata()?.len();
    let mut recv_bytes = 0u64;

    for _ in 0..chunk_cnt {
        let mut len_b = [0u8; 4];
        srv_out.read_exact(&mut len_b)?;
        let len = u32::from_le_bytes(len_b) as usize;
let mut data = vec![0u8; len];
srv_out.read_exact(&mut data)?;
let hash: [u8; 32] = Sha256::digest(&data).into();
if !index.contains_key(&hash) {
pack.write_all(&data)?;
index.insert(hash, CasEntry { offset, len: len as u32 });
offset += len as u64;
recv_bytes += len as u64;
}
}
pack.flush()?;
crate::save_index(repo, &index)?;
let tmp_path = repo.join("masks").join(format!("v{}.smask.tmp", version));
fs::write(&tmp_path, &mask_bytes)?;
let mut smask = Smask::from_file(&tmp_path)?;
for (h, entry) in &mut smask.dict {
if let Some(&loc_entry) = index.get(h) {
*entry = loc_entry;
}
}
fs::write(crate::mask_path(repo, version), smask.to_bytes())?;
fs::remove_file(tmp_path)?;
srv_in.write_all(&[CMD_QUIT])?;
srv_in.flush()?;
child.wait()?;
eprintln!(
"[smk] pulled v{} <- {} | received {} new chunks ({} B)",
version, remote, chunk_cnt, recv_bytes
);
Ok(())
}


