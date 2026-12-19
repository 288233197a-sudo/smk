use crate::smask::{CasEntry, Smask};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

pub fn load_peers(repo: &Path) -> Vec<PathBuf> {
    let p = repo.join("federation.tsv");
    if let Ok(raw) = fs::read_to_string(p) {
        raw.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect()
    } else {
        Vec::new()
    }
}

pub fn add_peer(repo: &Path, peer_repo: &Path) -> io::Result<()> {
    let abs = fs::canonicalize(peer_repo).unwrap_or_else(|_| peer_repo.to_path_buf());
    if !abs.join("cas.pack").exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "Peer path is not a valid .smk repository"));
    }
    let mut peers = load_peers(repo);
    if !peers.contains(&abs) {
        peers.push(abs.clone());
    }
    let out: String = peers.iter().map(|p| format!("{}\n", p.display())).collect();
    crate::tx::atomic_write(&repo.join("federation.tsv"), out.as_bytes())?;
    eprintln!("[smk] federation peer added: {}", abs.display());
    Ok(())
}

pub fn list_peers(repo: &Path) -> io::Result<()> {
    let peers = load_peers(repo);
    println!("=== SMK Object Federation Peers ({}) ===", peers.len());
    for (i, p) in peers.iter().enumerate() {
        let online = p.join("cas.pack").exists();
        let chunks = fs::metadata(p.join("cas.idx")).map(|m| m.len() / 44).unwrap_or(0);
        let bytes = fs::metadata(p.join("cas.pack")).map(|m| m.len()).unwrap_or(0);
        println!(
            "  [{}] {} | status: {} | chunks: {} | pack: {} B",
            i + 1,
            p.display(),
            if online { "ONLINE" } else { "OFFLINE" },
            chunks,
            bytes
        );
    }
    Ok(())
}

// Прозрачный поиск и верификация чанка по SHA-256 среди всех подключённых узлов федерации
pub fn fetch_federated_chunk(repo: &Path, hash: &[u8; 32]) -> io::Result<Vec<u8>> {
    for peer in load_peers(repo) {
        if let Ok(idx) = crate::load_index(&peer) {
            if let Some(&entry) = idx.get(hash) {
                if let Ok(Some(mmap)) = crate::map_pack(&peer) {
                    if let Ok(slice) = crate::slice_entry(&mmap, entry) {
                        if Sha256::digest(slice).as_slice() == hash {
                            return Ok(slice.to_vec());
                        }
                    }
                }
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "Object missing in local CAS and all federation peers"))
}

// Репликация недостающих объектов и проверка целостности по всей федерации
pub fn sync_federation(repo: &Path, verify: bool) -> io::Result<()> {
    let tx = crate::tx::TxGuard::begin(repo)?;
    let peers = load_peers(repo);
    let mut local_idx = crate::load_index(repo)?;
    let mut pack = BufWriter::new(OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?);
    let mut pack_offset = fs::metadata(repo.join("cas.pack"))?.len();

    let mut replicated_chunks = 0usize;
    let mut replicated_bytes = 0u64;
    let mut verified_objects = 0usize;

    let local_versions: HashSet<u32> = crate::get_versions(repo)?.into_iter().collect();
    let mut next_ver = local_versions.iter().copied().max().unwrap_or(0) + 1;

    for peer in &peers {
        if !peer.join("cas.pack").exists() {
            continue;
        }
        let peer_idx = crate::load_index(peer)?;
        let peer_mmap = match crate::map_pack(peer)? {
            Some(m) => m,
            None => continue,
        };

        // 1. Реплицируем недостающие CAS-объекты (чанки, FileNode, TreeNode)
        for (h, entry) in &peer_idx {
            if !local_idx.contains_key(h) {
                let slice = crate::slice_entry(&peer_mmap, *entry)?;
                if Sha256::digest(slice).as_slice() != h {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "Integrity error on federated peer object"));
                }
                pack.write_all(slice)?;
                local_idx.insert(*h, CasEntry { offset: pack_offset, len: entry.len });
                pack_offset += entry.len as u64;
                replicated_chunks += 1;
                replicated_bytes += entry.len as u64;
            } else if verify {
                let slice = crate::slice_entry(&peer_mmap, *entry)?;
                if Sha256::digest(slice).as_slice() != h {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "Peer integrity audit failed"));
                }
                verified_objects += 1;
            }
        }

        // 2. Реплицируем манифесты эпох с перепривязкой локальных смещений
        for pv in crate::get_versions(peer)? {
            let mut smask = Smask::from_file(&crate::mask_path(peer, pv))?;
            for (h, e) in &mut smask.dict {
                if let Some(&loc_e) = local_idx.get(h) {
                    *e = loc_e;
                }
            }
            smask.epoch_id = next_ver;
            crate::tx::atomic_write(&crate::mask_path(repo, next_ver), &smask.to_bytes())?;
            crate::refs::append_meta(repo, next_ver, "federation", &format!("replicated from {} v{}", peer.display(), pv))?;
            next_ver += 1;
        }
    }

    pack.flush()?;
    drop(pack);
    crate::save_index(repo, &local_idx)?;
    tx.commit()?;

    eprintln!(
        "[smk] federation sync complete | replicated {} objects ({} B) | verified {} existing",
        replicated_chunks, replicated_bytes, verified_objects
    );
    Ok(())
}
