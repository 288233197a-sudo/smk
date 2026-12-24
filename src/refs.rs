use std::collections::HashMap;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Refs {
    pub head: String,
    pub branches: BTreeMap<String, u32>,
    pub tags: BTreeMap<String, u32>,
}

impl Refs {
    pub fn load(repo: &Path) -> io::Result<Self> {
        let path = repo.join("refs.tsv");
        let mut refs = Self {
            head: "main".to_string(),
            branches: BTreeMap::new(),
            tags: BTreeMap::new(),
        };
        if !path.exists() {
            return Ok(refs);
        }
        for line in fs::read_to_string(path)?.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            match parts.as_slice() {
                ["HEAD", name] => refs.head = (*name).to_string(),
                ["branch", name, ver] => {
                    if let Ok(v) = ver.parse() {
                        refs.branches.insert((*name).to_string(), v);
                    }
                }
                ["tag", name, ver] => {
                    if let Ok(v) = ver.parse() {
                        refs.tags.insert((*name).to_string(), v);
                    }
                }
                _ => {}
            }
        }
        Ok(refs)
    }

    pub fn save(&self, repo: &Path) -> io::Result<()> {
        let mut out = format!("HEAD\t{}\n", self.head);
        for (name, ver) in &self.branches {
            out.push_str(&format!("branch\t{}\t{}\n", name, ver));
        }
        for (name, ver) in &self.tags {
            out.push_str(&format!("tag\t{}\t{}\n", name, ver));
        }
        crate::tx::atomic_write(&repo.join("refs.tsv"), out.as_bytes())
    }

    pub fn resolve(&self, rev: &str) -> io::Result<u32> {
        if rev == "HEAD" {
            return self.branches.get(&self.head).copied().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("Branch '{}' has no snapshots yet", self.head))
            });
        }
        if let Some(&v) = self.branches.get(rev) {
            return Ok(v);
        }
        if let Some(&v) = self.tags.get(rev) {
            return Ok(v);
        }
        let cleaned = rev.strip_prefix('v').unwrap_or(rev);
        cleaned.parse::<u32>().map_err(|_| {
            io::Error::new(io::ErrorKind::NotFound, format!("Unknown revision, branch, or tag: '{}'", rev))
        })
    }
}

#[allow(dead_code)]
pub fn append_meta(repo: &Path, epoch: u32, branch: &str, message: &str) -> io::Result<()> {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let clean_msg = message.replace(['\t', '\n', '\r'], " ");
    let mut f = OpenOptions::new().create(true).append(true).open(repo.join("meta.tsv"))?;
    writeln!(f, "{}\t{}\t{}\t{}", epoch, ts, branch, clean_msg)
}

pub fn cmd_branch(repo: &Path, name: Option<String>, switch: bool) -> io::Result<()> {
    let mut refs = Refs::load(repo)?;
    match name {
        None => {
            if refs.branches.is_empty() {
                println!("* {} (unborn)", refs.head);
            }
            for (b, v) in &refs.branches {
                let mark = if b == &refs.head { "*" } else { " " };
                println!("{} {} -> v{}", mark, b, v);
            }
        }
        Some(target) => {
            let cur_ver = refs.branches.get(&refs.head).copied().unwrap_or(0);
            if !refs.branches.contains_key(&target) && cur_ver > 0 {
                refs.branches.insert(target.clone(), cur_ver);
                eprintln!("[smk] created branch '{}' at v{}", target, cur_ver);
            }
            if switch {
                refs.head = target.clone();
                eprintln!("[smk] switched to branch '{}'", target);
            }
            refs.save(repo)?;
        }
    }
    Ok(())
}

pub fn cmd_tag(repo: &Path, name: Option<String>, rev: Option<String>) -> io::Result<()> {
    let mut refs = Refs::load(repo)?;
    match name {
        None => {
            for (t, v) in &refs.tags {
                println!("{} -> v{}", t, v);
            }
        }
        Some(tag_name) => {
            let target_rev = rev.as_deref().unwrap_or("HEAD");
            let ver = refs.resolve(target_rev)?;
            refs.tags.insert(tag_name.clone(), ver);
            refs.save(repo)?;
            eprintln!("[smk] tagged v{} as '{}'", ver, tag_name);
        }
    }
    Ok(())
}

pub fn cmd_log(repo: &Path, max_count: Option<usize>, oneline: bool) -> io::Result<()> {
    let refs = Refs::load(repo)?;
    let meta_path = repo.join("meta.tsv");
    if !meta_path.exists() {
        println!("No snapshots recorded yet.");
        return Ok(());
    }
    let content = fs::read_to_string(meta_path)?;
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();

    for line in lines.into_iter().rev().take(max_count.unwrap_or(usize::MAX)) {
        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        if parts.len() == 4 {
            let epoch: u32 = parts[0].parse().unwrap_or(0);
            let ts = parts[1];
            let branch = parts[2];
            let msg = parts[3];

            let mut labels = Vec::new();
            for (b, &v) in &refs.branches {
                if v == epoch {
                    labels.push(if b == &refs.head { format!("HEAD -> {}", b) } else { b.clone() });
                }
            }
            for (t, &v) in &refs.tags {
                if v == epoch {
                    labels.push(format!("tag: {}", t));
                }
            }
            let badge = if labels.is_empty() { String::new() } else { format!(" [{}]", labels.join(", ")) };
            if oneline {
                println!("v{}{} {}", epoch, badge, msg);
            } else {
                println!("v{}{} | ts:{} | ({}) {}", epoch, badge, ts, branch, msg);
            }
        }
    }
    Ok(())
}



pub fn append_meta_stats(
    repo: &Path,
    version: u32,
    branch: &str,
    msg: &str,
    logical_b: u64,
    patch_cnt: usize,
    patch_b: u64,
    new_b: u64,
) -> io::Result<()> {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let clean_msg = msg.replace(['\t', '\n', '\r'], " ");
    let mut f = OpenOptions::new().create(true).append(true).open(repo.join("meta.tsv"))?;
    writeln!(f, "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}", version, ts, branch, clean_msg, logical_b, patch_cnt, patch_b, new_b)
}


pub fn record_merge_parent(repo: &Path, epoch_id: u32, second_parent: u32) -> io::Result<()> {
    let p_path = repo.join("parents.tsv");
    let mut raw = fs::read_to_string(&p_path).unwrap_or_default();
    raw.push_str(&format!("{}\t{}\n", epoch_id, second_parent));
    crate::tx::atomic_write(&p_path, raw.as_bytes())
}

pub fn load_merge_parents(repo: &Path) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    if let Ok(raw) = fs::read_to_string(repo.join("parents.tsv")) {
        for line in raw.lines() {
            if let Some((a, b)) = line.split_once('\t') {
                if let (Ok(ep), Ok(p2)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                    map.insert(ep, p2);
                }
            }
        }
    }
    map
}


