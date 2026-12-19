use crate::smask::{CasEntry, Smask};
use std::collections::{HashMap, HashSet};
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

fn load_fed_state(repo: &Path) -> HashMap<(String, u32), u32> {
    let mut map = HashMap::new();
    if let Ok(raw) = fs::read_to_string(repo.join("federation_state.tsv")) {
        for line in raw.lines() {
            let p: Vec<&str> = line.split('\t').collect();
            if p.len() == 3 {
                if let (Ok(rv), Ok(lv)) = (p[1].parse::<u32>(), p[2].parse::<u32>()) {
                    map.insert((p[0].to_string(), rv), lv);
                }
            }
        }
    }
    map
}

fn save_fed_state(repo: &Path, state: &HashMap<(String, u32), u32>) -> io::Result<()> {
    let mut lines: Vec<String> = state
        .iter()
        .map(|((peer, rv), lv)| format!("{}\t{}\t{}\n", peer, rv, lv))
        .collect();
    lines.sort();
    crate::tx::atomic_write(&repo.join("federation_state.tsv"), lines.concat().as_bytes())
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

pub fn fetch_federated_chunk(repo: &Path, hash: &[u8; 32]) -> io::Result<Vec<u8>> {
    for peer in load_peers(repo) {
        if let Ok(idx) = crate::load_index(&peer) {
            if let Some(&entry) = idx.get(hash) {
                if let Ok(Some(mmap)) = crate::map_pack(&peer) {
                    if let Ok(decoded) = crate::read_cas_verified(&mmap, entry, hash) {
                        return Ok(decoded);
                    }
                }
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "Object missing in local CAS and all federation peers"))
}

pub fn sync_federation(repo: &Path, verify: bool) -> io::Result<()> {
    let tx = crate::tx::TxGuard::begin(repo)?;
    let peers = load_peers(repo);
    let mut local_idx = crate::load_index(repo)?;
    let mut fed_state = load_fed_state(repo);
    let mut refs = crate::refs::Refs::load(repo)?;

    let mut pack = BufWriter::new(OpenOptions::new().create(true).append(true).open(repo.join("cas.pack"))?);
    let mut pack_offset = fs::metadata(repo.join("cas.pack"))?.len();

    let mut replicated_chunks = 0usize;
    let mut replicated_bytes = 0u64;
    let mut verified_objects = 0usize;
    let mut skipped_offline = 0usize;
    let mut skipped_corrupt = 0usize;

    let local_versions: HashSet<u32> = crate::get_versions(repo)?.into_iter().collect();
    let mut next_ver = local_versions.iter().copied().max().unwrap_or(0) + 1;

    for (peer_idx_num, peer) in peers.iter().enumerate() {
        if !peer.join("cas.pack").exists() {
            skipped_offline += 1;
            eprintln!("[smk] warning: federation peer offline, skipping -> {}", peer.display());
            continue;
        }
        let peer_idx = match crate::load_index(peer) {
            Ok(i) => i,
            Err(_) => {
                skipped_offline += 1;
                continue;
            }
        };
        let peer_mmap = match crate::map_pack(peer) {
            Ok(Some(m)) => m,
            _ => continue,
        };

        let mut peer_has_corrupt = false;
        for (h, entry) in &peer_idx {
            if !local_idx.contains_key(h) {
                match crate::read_cas_verified(&peer_mmap, *entry, h) {
                    Ok(decoded) => {
                        let raw_disk = crate::slice_entry(&peer_mmap, *entry)?;
                        let disk_len = (entry.len & !crate::COMPRESSED_FLAG) as u64;
                        pack.write_all(raw_disk)?;
                        local_idx.insert(*h, CasEntry { offset: pack_offset, len: entry.len });
                        pack_offset += disk_len;
                        replicated_chunks += 1;
                        let _ = decoded;
                        replicated_bytes += (entry.len & !crate::COMPRESSED_FLAG) as u64;
                    }
                    _ => {
                        skipped_corrupt += 1;
                        peer_has_corrupt = true;
                        eprintln!("[smk] warning: corrupted object skipped on peer {}", peer.display());
                    }
                }
            } else if verify {
                match crate::read_cas_verified(&peer_mmap, *entry, h) {
                    Ok(_) => {
                        verified_objects += 1;
                    }
                    _ => {
                        skipped_corrupt += 1;
                        peer_has_corrupt = true;
                    }
                }
            }
        }

        if peer_has_corrupt {
            continue;
        }

        let peer_key = peer.to_string_lossy().into_owned();
        if let Ok(p_vers) = crate::get_versions(peer) {
            for pv in p_vers {
                // Idempotent sync: skip already replicated remote epochs
                if fed_state.contains_key(&(peer_key.clone(), pv)) {
                    continue;
                }
                if let Ok(mut smask) = Smask::from_file(&crate::mask_path(peer, pv)) {
                    // Ensure all required dictionary objects exist locally
                    if smask.dict.iter().any(|(h, _)| !local_idx.contains_key(h)) {
                        skipped_corrupt += 1;
                        continue;
                    }
                    for (h, e) in &mut smask.dict {
                        if let Some(&loc_e) = local_idx.get(h) {
                            *e = loc_e;
                        }
                    }
                    let assigned_ver = next_ver;
                    next_ver += 1;
                    smask.epoch_id = assigned_ver;
                    crate::tx::atomic_write(&crate::mask_path(repo, assigned_ver), &smask.to_bytes())?;
                    crate::refs::append_meta(
                        repo,
                        assigned_ver,
                        "federation",
                        &format!("replicated from peer#{} v{}", peer_idx_num + 1, pv),
                    )?;
                    fed_state.insert((peer_key.clone(), pv), assigned_ver);
                    // Namespace remote branch to avoid branch name collisions
                    refs.branches.insert(format!("fed/peer{}/main", peer_idx_num + 1), assigned_ver);
                }
            }
        }
    }

    pack.flush()?;
    drop(pack);
    crate::save_index(repo, &local_idx)?;
    save_fed_state(repo, &fed_state)?;
    refs.save(repo)?;
    tx.commit()?;

    eprintln!(
        "[smk] federation sync complete | replicated {} objects ({} B) | verified {} | offline peers: {} | corrupt skipped: {}",
        replicated_chunks, replicated_bytes, verified_objects, skipped_offline, skipped_corrupt
    );
    Ok(())
}





