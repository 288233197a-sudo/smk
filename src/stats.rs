use crate::smask::{Inst, Smask};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

pub struct RepoStats {
    pub epochs: usize,
    pub unique_chunks: usize,
    pub physical_bytes: u64,
    pub logical_bytes: u64,
    pub patch_count: usize,
    pub patch_inline_bytes: u64,
    pub saved_bytes: u64,
    pub ratio: f64,
}

pub fn compute_stats(repo: &Path) -> io::Result<RepoStats> {
    let versions = crate::get_versions(repo)?;
    let physical_bytes = fs::metadata(repo.join("cas.pack")).map(|m| m.len()).unwrap_or(0);
    let unique_chunks = fs::metadata(repo.join("cas.idx")).map(|m| (m.len() / 44) as usize).unwrap_or(0);

    let mut logical_bytes = 0u64;
    let mut patch_count = 0usize;
    let mut patch_inline_bytes = 0u64;

    for v in &versions {
        let m = Smask::from_file(&crate::mask_path(repo, *v))?;
        let dict_sizes: HashMap<u32, u64> = m
            .dict
            .iter()
            .enumerate()
            .map(|(i, (_, e))| (i as u32, e.len as u64))
            .collect();

        for inst in &m.instructions {
            match inst {
                Inst::Keep(idx) => {
                    logical_bytes += dict_sizes.get(idx).copied().unwrap_or(0);
                }
                Inst::Patch { base_idx, delta } => {
                    patch_count += 1;
                    patch_inline_bytes += delta.len() as u64;
                    // Original chunk size is closely bounded by base chunk size
                    logical_bytes += dict_sizes.get(base_idx).copied().unwrap_or(delta.len() as u64);
                }
            }
        }
    }

    let total_stored = physical_bytes + patch_inline_bytes;
    let saved_bytes = logical_bytes.saturating_sub(total_stored);
    let ratio = if total_stored > 0 && logical_bytes > 0 {
        logical_bytes as f64 / total_stored as f64
    } else {
        1.0
    };

    Ok(RepoStats {
        epochs: versions.len(),
        unique_chunks,
        physical_bytes,
        logical_bytes,
        patch_count,
        patch_inline_bytes,
        saved_bytes,
        ratio,
    })
}

pub fn cmd_stats(repo: &Path) -> io::Result<()> {
    let st = compute_stats(repo)?;
    let pct = if st.logical_bytes > 0 {
        (st.saved_bytes as f64 / st.logical_bytes as f64) * 100.0
    } else {
        0.0
    };
    println!("=== SMK Storage Analytics ===");
    println!("Epochs stored      : {}", st.epochs);
    println!("Unique CAS chunks  : {}", st.unique_chunks);
    println!("Logical volume     : {} B", st.logical_bytes);
    println!("Physical CAS pack  : {} B", st.physical_bytes);
    println!("Inline PATCHes     : {} ({} B)", st.patch_count, st.patch_inline_bytes);
    println!("Space saved        : {} B ({:.1}%)", st.saved_bytes, pct);
    println!("Deduplication ratio: {:.2}x", st.ratio);
    Ok(())
}
