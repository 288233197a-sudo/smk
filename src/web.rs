use crate::refs::Refs;
use crate::smask::{Inst, Smask};
use crate::tree::TREE_MAGIC;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};

fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse::<u32>().ok()
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn parse_form(body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(url_decode(k), url_decode(v));
        }
    }
    map
}

fn inspect_tree_stream<R: Read>(r: &mut R, target: Option<&str>, max_prev: usize) -> io::Result<(Vec<(String, u64)>, Option<(String, u64, Vec<u8>)>)> {
    let mut files = Vec::new();
    let mut selected = None;
    let mut len_buf = [0u8; 2];
    loop {
        r.read_exact(&mut len_buf)?;
        let path_len = u16::from_le_bytes(len_buf) as usize;
        if path_len == 0 {
            break;
        }
        let mut p_bytes = vec![0u8; path_len];
        r.read_exact(&mut p_bytes)?;
        let path = String::from_utf8_lossy(&p_bytes).into_owned();
        let mut size_buf = [0u8; 8];
        r.read_exact(&mut size_buf)?;
        let size = u64::from_le_bytes(size_buf);
        files.push((path.clone(), size)); if target == Some(path.as_str()) { let take = (size as usize).min(max_prev); let mut prev = vec![0u8; take]; r.read_exact(&mut prev)?; let rem = size.saturating_sub(take as u64); if rem > 0 { io::copy(&mut r.by_ref().take(rem), &mut io::sink())?; } selected = Some((path, size, prev)); } else { io::copy(&mut r.by_ref().take(size), &mut io::sink())?; } } Ok((files, selected)) } /*
        r.read_exact(&mut content)?;
        files.push((path, content));
    }
    */

// Безопасный конструктор HTML-тегов без угловых скобок в литералах
fn h(tag: &str, attrs: &str, inner: &str) -> String {
    let open = 60 as char;
    let close = 62 as char;
    if attrs.is_empty() {
        format!("{open}{tag}{close}{inner}{open}/{tag}{close}")
    } else {
        format!("{open}{tag} {attrs}{close}{inner}{open}/{tag}{close}")
    }
}

fn h_void(tag: &str, attrs: &str) -> String {
    let open = 60 as char;
    let close = 62 as char;
    format!("{open}{tag} {attrs}{close}")
}

fn link(href: &str, text: &str) -> String {
    h("a", &format!("href='{}'", href), text)
}

fn inp(name: &str, ph: &str, val: &str) -> String {
    h_void("input", &format!("type='text' name='{}' placeholder='{}' value='{}'", name, ph, esc(val)))
}

fn btn(label: &str, sec: bool) -> String {
    let cls = if sec { " class='sec'" } else { "" };
    h("button", &format!("type='submit'{}", cls), label)
}

fn tr(cells: &[String], header: bool) -> String {
    let cell_tag = if header { "th" } else { "td" };
    let inner: String = cells.iter().map(|c| h(cell_tag, "", c)).collect();
    h("tr", "", &inner)
}

fn render_layout(title: &str, status: Option<&str>, body: &str) -> String {
    let banner = match status {
        Some(m) if !m.is_empty() => h("div", "class='card ok'", &esc(m)),
        _ => String::new(),
    };
    let css = "body{font-family:monospace;background:#0d1117;color:#c9d1d9;margin:0;padding:24px;line-height:1.5}\
    .wrap{max-width:1000px;margin:0 auto}header{display:flex;justify-content:space-between;border-bottom:1px solid #30363d;padding-bottom:12px;margin-bottom:20px}\
    a{color:#58a6ff;text-decoration:none}a:hover{text-decoration:underline}\
    .card{background:#161b22;border:1px solid #30363d;border-radius:6px;padding:16px;margin-bottom:16px}\
    .ok{border-color:#2ea043;background:#23863622;color:#3fb950}\
    .badge{background:#1f6feb33;color:#58a6ff;border:1px solid #1f6feb;padding:2px 8px;border-radius:12px;font-size:12px;margin-left:6px}\
    .tag{background:#23863633;color:#3fb950;border:1px solid #238636;padding:2px 8px;border-radius:12px;font-size:12px;margin-left:6px}\
    table{width:100%;border-collapse:collapse}th,td{text-align:left;padding:8px;border-bottom:1px solid #21262d}\
    pre{background:#010409;padding:14px;border-radius:6px;overflow-x:auto;border:1px solid #30363d}\
    .muted{color:#8b949e;font-size:13px}.row{display:flex;gap:10px;align-items:center;flex-wrap:wrap;margin-bottom:8px}\
    input,select{background:#0d1117;border:1px solid #30363d;color:#c9d1d9;padding:6px 10px;border-radius:6px;font-family:inherit}\
    button{background:#238636;color:#fff;border:1px solid #2ea043;padding:6px 14px;border-radius:6px;cursor:pointer;font-family:inherit;font-weight:600}\
    button.sec{background:#21262d;border-color:#30363d;color:#c9d1d9}";

    let nav = format!(
        "{} &middot; {} &middot; {} &middot; {} &middot; {}",
        link("/", "Epochs &amp; Snap"), link("/timeline", "Timeline"),
        link("/diff", "Diff"),
        link("/ops", "Branches &amp; Ops"),
        link("/settings", "Remote &amp; Settings")
    );
    let head = h("head", "", &format!("{}{}", h("title", "", &format!("{} - smk", esc(title))), h("style", "", css)));
    let brand = format!("{} {}", h("strong", "", &link("/", "smk")), h("span", "class='muted'", "// zero-copy CAS"));
    let hdr = h("header", "", &format!("{}{}", h("div", "", &brand), h("nav", "", &nav)));
    let wrap = h("div", "class='wrap'", &format!("{}{}{}", hdr, banner, body));
    h("html", "", &format!("{}{}", head, h("body", "", &wrap)))
}

fn page_index(repo: &Path, status: Option<&str>) -> io::Result<String> {
    let refs = Refs::load(repo).unwrap_or(Refs { head: "main".into(), branches: Default::default(), tags: Default::default() });
    let desc = fs::read_to_string(repo.join("description.txt")).unwrap_or_else(|_| "Zero-copy streaming CAS repository".into());
    let st = crate::stats::compute_stats(repo).unwrap_or(crate::stats::RepoStats {
        epochs: 0, unique_chunks: 0, physical_bytes: 0, logical_bytes: 0, patch_count: 0, patch_inline_bytes: 0, saved_bytes: 0, ratio: 1.0
    });
    let pct = if st.logical_bytes > 0 { (st.saved_bytes as f64 / st.logical_bytes as f64) * 100.0 } else { 0.0 };

    let mut reg_rows = tr(&["Artifact Tag".into(), "Epoch".into(), "Direct Download API".into()], true);
    for (tag_name, ver) in &refs.tags {
        let art_url = format!("/artifacts/{}", url_encode(tag_name));
        reg_rows.push_str(&tr(&[
            h("span", "class='tag'", &esc(tag_name)),
            link(&format!("/v/{}", ver), &format!("v{}", ver)),
            link(&art_url, &art_url)
        ], false));
    }
    let reg_block = if refs.tags.is_empty() {
        String::new()
    } else {
        h("div", "class='card'", &format!("{}{}", h("h4", "", "Artifact Registry (Tagged Releases / Models)"), h("table", "", &reg_rows)))
    };

    let top = format!("{}{}", h("div", "class='card'", &format!(
        "{}{}{}",
        h("div", "", &h("strong", "", &esc(&desc))),
        h("div", "class='muted'", &format!("HEAD: {} | Physical CAS: {} B ({} chunks) | Logical: {} B", h("span", "class='badge'", &esc(&refs.head)), st.physical_bytes, st.unique_chunks, st.logical_bytes)),
        h("div", "class='muted'", &format!("Space Saved: {} B ({:.1}%) | Deduplication Ratio: {:.2}x | Inline PATCHes: {}", st.saved_bytes, pct, st.ratio, st.patch_count))
    )), reg_block);

    let snap_form = h("form", "method='POST' action='/action/snap' class='row'", &format!(
        "{}{}{}{}", inp("input", "File or directory (e.g. ./src)", ""), inp("message", "Snapshot message", "web snapshot"), inp("base", "Base rev (opt)", ""), btn("Snap", false)
    ));
    let snap_card = h("div", "class='card'", &format!("{}{}", h("h4", "", "Record Snapshot (smk snap)"), snap_form));

    let mut rows = tr(&["Epoch".into(), "Branch".into(), "Message".into(), "Actions".into()], true);
    let meta_path = repo.join("meta.tsv");
    if meta_path.exists() {
        for line in fs::read_to_string(meta_path)?.lines().filter(|l| !l.trim().is_empty()).rev() {
            let p: Vec<&str> = line.splitn(4, '\t').collect();
            if p.len() == 4 {
                let ep = parse_u32(p[0]).unwrap_or(0);
                let mut badges = String::new();
                for (b, &v) in &refs.branches {
                    if v == ep { badges.push_str(&h("span", "class='badge'", &esc(b))); }
                }
                for (t, &v) in &refs.tags {
                    if v == ep { badges.push_str(&h("span", "class='tag'", &esc(t))); }
                }
                let diff_l = if ep > 1 { format!("{} &middot; ", link(&format!("/diff?v1={}&v2={}", ep - 1, ep), "diff")) } else { String::new() };
                let ep_cell = format!("{}{}", link(&format!("/v/{}", ep), &h("strong", "", &format!("v{}", ep))), badges);
                let act_cell = format!("{}{}", diff_l, link(&format!("/raw/{}", ep), "stream"));
                rows.push_str(&tr(&[ep_cell, esc(p[2]), esc(p[3]), act_cell], false));
            }
        }
    }
    let log_card = h("div", "class='card'", &format!("{}{}", h("h3", "", "Epoch History (smk log)"), h("table", "", &rows)));
    Ok(render_layout("Repository", status, &format!("{}{}{}", top, snap_card, log_card)))
}

fn page_timeline(repo: &Path, status: Option<&str>) -> io::Result<String> {
    let refs = Refs::load(repo).unwrap_or(Refs { head: "main".into(), branches: Default::default(), tags: Default::default() });
    let versions = crate::get_versions(repo)?;
    let mut cards = String::new();

    for v in versions.into_iter().rev() {
        let smask = Smask::from_file(&crate::mask_path(repo, v))?;
        let mut total_b = 0u64;
        let mut patch_b = 0u64;
        let mut patch_c = 0usize;
        for inst in &smask.instructions {
            match inst {
                Inst::Keep(idx) => total_b += smask.dict[*idx as usize].1.len as u64,
                Inst::Patch { base_idx, delta } => {
                    patch_c += 1;
                    patch_b += delta.len() as u64;
                    total_b += smask.dict[*base_idx as usize].1.len as u64;
                }
            }
        }
        let mut badges = String::new();
        for (b, &bv) in &refs.branches { if bv == v { badges.push_str(&h("span", "class='badge'", &esc(b))); } }
        for (t, &tv) in &refs.tags { if tv == v { badges.push_str(&h("span", "class='tag'", &esc(t))); } }

        let diff_link = if v > 1 { link(&format!("/diff?v1={}&v2={}", v - 1, v), "Compare with prev") } else { String::new() };
        let hdr = format!(
            "{} {} &middot; base: v{} &middot; {}",
            link(&format!("/v/{}", v), &h("strong", "", &format!("Epoch v{}", v))),
            badges,
            smask.base_epoch_id,
            diff_link
        );
        let pct_patch = if total_b > 0 { ((patch_b as f64 / total_b as f64) * 100.0).min(100.0) } else { 0.0 };
        let bar = h("div", "style='background:#21262d;height:8px;border-radius:4px;margin:8px 0;overflow:hidden'", &h("div", &format!("style='background:#3fb950;height:100%;width:{:.1}%'", pct_patch.max(4.0)), ""));
        let info = h("div", "class='muted'", &format!("Logical: {} B | Dict chunks: {} | Inline PATCHes: {} ({} B) | Dropped: {}", total_b, smask.dict.len(), patch_c, patch_b, smask.drops.len()));
        cards.push_str(&h("div", "class='card'", &format!("{}{}{}", hdr, bar, info)));
    }

    if cards.is_empty() {
        cards = h("div", "class='card'", "No epochs recorded yet.");
    }
    Ok(render_layout("Timeline", status, &format!("{}{}", h("h3", "", "SMK Interactive Timeline"), cards)))
}
fn page_diff_view(repo: &Path, query: &str, status: Option<&str>) -> io::Result<String> {
    let params = parse_form(query);
    let r1 = params.get("v1").cloned().unwrap_or_else(|| "1".into());
    let r2 = params.get("v2").cloned().unwrap_or_else(|| "HEAD".into());

    let form = h("form", "method='GET' action='/diff' class='row'", &format!(
        "From: {} To: {} {}", inp("v1", "v1", &r1), inp("v2", "HEAD", &r2), btn("Compare", false)
    ));
    let mut out = h("div", "class='card'", &format!("{}{}", h("h3", "", "Zero-CAS Metadata Diff (smk diff)"), form));

    if let Ok(refs) = Refs::load(repo) {
        if let (Ok(v1), Ok(v2)) = (refs.resolve(&r1), refs.resolve(&r2)) {
            if let (Ok(m1), Ok(m2)) = (Smask::from_file(&crate::mask_path(repo, v1)), Smask::from_file(&crate::mask_path(repo, v2))) {
                let map1: HashMap<[u8; 32], u32> = m1.dict.into_iter().map(|(h, e)| (h, e.len)).collect();
                let map2: HashMap<[u8; 32], u32> = m2.dict.into_iter().map(|(h, e)| (h, e.len)).collect();
 let (mut kc, mut kb, mut ic, mut ib, mut dc, mut db) = (0, 0u64, 0, 0u64, 0, 0u64);
let (mut pc, mut pb) = (0usize, 0usize);
for inst in &m2.instructions {
if let Inst::Patch { delta, .. } = inst { pc += 1; pb += delta.len(); }
}
for (hash, len) in &map2 {
if map1.contains_key(hash) { kc += 1; kb += *len as u64; } else { ic += 1; ib += *len as u64; }
}
for (hash, len) in &map1 {
if !map2.contains_key(hash) { dc += 1; db += *len as u64; }
}
let mut tbl = tr(&["Op".into(), "Count".into(), "Volume".into()], true);
tbl.push_str(&tr(&[h("strong", "", "KEEP"), format!("{} chunks", kc), format!("{} B", kb)], false));
tbl.push_str(&tr(&[h("strong", "", "PATCH"), format!("{} deltas", pc), format!("{} B (inline)", pb)], false));
tbl.push_str(&tr(&[h("strong", "", "INSERT"), format!("{} chunks", ic), format!("+{} B", ib)], false));
tbl.push_str(&tr(&[h("strong", "", "DROP"), format!("{} chunks", dc), format!("-{} B", db)], false));
out.push_str(&h("div", "class='card'", &format!("{}{}", h("h4", "", &format!("Result: v{} to v{}", v1, v2)), h("table", "", &tbl))));
}
}
}
Ok(render_layout("Diff", status, &out))
}
fn page_ops(repo: &Path, status: Option<&str>) -> io::Result<String> {
let refs = Refs::load(repo)?;
let chk = format!("{} Switch HEAD", h_void("input", "type='checkbox' name='switch' value='1' checked"));
let b_form = h("form", "method='POST' action='/action/branch' class='row'", &format!("{}{}{}", inp("name", "feature-branch", ""), chk, btn("Create / Switch", false)));
let mut b_rows = tr(&["Branch".into(), "Target".into(), "Action".into()], true);
for (b, v) in &refs.branches {
let act = if b == &refs.head {
h("span", "class='muted'", "active HEAD")
} else {
let hid = format!("{}{}", h_void("input", &format!("type='hidden' name='name' value='{}'", esc(b))), h_void("input", "type='hidden' name='switch' value='1'"));
h("form", "method='POST' action='/action/branch' style='margin:0'", &format!("{}{}", hid, btn("Switch", true)))
};
b_rows.push_str(&tr(&[h("strong", "", &esc(b)), link(&format!("/v/{}", v), &format!("v{}", v)), act], false));
}
let b_card = h("div", "class='card'", &format!("{}{}{}", h("h3", "", "Branches (smk branch)"), b_form, h("table", "", &b_rows)));
let t_form = h("form", "method='POST' action='/action/tag' class='row'", &format!("{}{}{}", inp("name", "v1.0-prod", ""), inp("rev", "HEAD or v1", "HEAD"), btn("Create Tag", false)));
let mut t_rows = tr(&["Tag".into(), "Target".into()], true);
for (t, v) in &refs.tags {
t_rows.push_str(&tr(&[h("strong", "", &esc(t)), link(&format!("/v/{}", v), &format!("v{}", v))], false));
}
let t_card = h("div", "class='card'", &format!("{}{}{}", h("h3", "", "Tags (smk tag)"), t_form, h("table", "", &t_rows)));
let opts = format!("{}{}{}", h("option", "value=''", "keep both (*.conflict)"), h("option", "value='ours'", "ours"), h("option", "value='theirs'", "theirs"));
let sel = h("select", "name='strategy'", &opts);
let m_form = h("form", "method='POST' action='/action/merge' class='row'", &format!("Merge: {} {} {}", inp("source", "source branch", ""), sel, btn("Merge into HEAD", false)));
let r_form = h("form", "method='POST' action='/action/rebase' class='row'", &format!("Rebase: {} onto {} {}", inp("rev", "rev (e.g. 3)", ""), inp("onto", "onto (e.g. 1)", ""), btn("Rebase --onto", true)));
let mr_card = h("div", "class='card'", &format!("{}{}{}", h("h3", "", "Merge & Rebase"), m_form, r_form));
let c_form = h("form", "method='POST' action='/action/checkout' class='row'", &format!("Checkout: {} to {} {}", inp("rev", "HEAD or v1", "HEAD"), inp("output", "./out_dir", ""), btn("Materialize", false)));
let g_form = h("form", "method='POST' action='/action/import-git' class='row'", &format!("Import Git: {} {}", inp("git_repo", "C:/path/to/git-repo", ""), btn("Stream Import", true)));
let cg_card = h("div", "class='card'", &format!("{}{}{}", h("h3", "", "Checkout & Git Migration"), c_form, g_form));
Ok(render_layout("Branches & Ops", status, &format!("{}{}{}{}", b_card, t_card, mr_card, cg_card)))
}
fn page_settings(repo: &Path, status: Option<&str>) -> io::Result<String> {
let desc = fs::read_to_string(repo.join("description.txt")).unwrap_or_default();
let pack_size = fs::metadata(repo.join("cas.pack")).map(|m| m.len()).unwrap_or(0);
let idx_count = fs::metadata(repo.join("cas.idx")).map(|m| m.len() / 44).unwrap_or(0);
let push_f = h("form", "method='POST' action='/action/push' class='row'", &format!("Push: {} rev {} {}", inp("remote", "user@host:/srv/repo.smk", ""), inp("rev", "HEAD", "HEAD"), btn("Push SSH", false)));
let pull_f = h("form", "method='POST' action='/action/pull' class='row'", &format!("Pull: {} ver {} {}", inp("remote", "user@host:/srv/repo.smk", ""), inp("version", "1", "1"), btn("Pull SSH", true)));
let net_card = h("div", "class='card'", &format!("{}{}{}", h("h3", "", "SSH Remote Sync (smk push / pull)"), push_f, pull_f));
let desc_f = h("form", "method='POST' action='/action/desc' class='row'", &format!("{}{}", inp("desc", "Repository description", &desc), btn("Save Description", false)));
let desc_card = h("div", "class='card'", &format!("{}{}", h("h3", "", "Repository Settings"), desc_f));
let gc_f = h("form", "method='POST' action='/action/gc' style='display:inline'", &btn("Run GC (smk gc)", false));
let init_f = h("form", "method='POST' action='/action/init' style='display:inline;margin-left:8px'", &btn("Re-init (smk init)", true));
let info = h("p", "class='muted'", &format!("Path: {} | Pack: {} B | Chunks: {}", esc(&repo.display().to_string()), pack_size, idx_count));
let cas_card = h("div", "class='card'", &format!("{}{}{}{}", h("h3", "", "CAS Storage & Maintenance"), info, gc_f, init_f));
Ok(render_layout("Remote & Settings", status, &format!("{}{}{}", net_card, desc_card, cas_card)))
}
fn page_epoch(repo: &Path, version: u32, file_filter: Option<&str>) -> io::Result<String> {
    let smask = Smask::from_file(&crate::mask_path(repo, version))?;
    let patch_cnt = smask.instructions.iter().filter(|i| matches!(i, Inst::Patch { .. })).count();

    let (mut pipe_r, mut pipe_w) = io::pipe()?;
    let repo_c = repo.to_path_buf();
    let prod = std::thread::spawn(move || -> io::Result<()> { crate::stream_to_writer(&repo_c, version, &mut BufWriter::new(&mut pipe_w)) });
    let mut magic = [0u8; 8];
    let n_magic = pipe_r.read(&mut magic)?;

    let title_h = h("h3", "", &format!("Epoch v{} {}", version, h("span", "class='muted'", &format!("(base: v{})", smask.base_epoch_id))));
    let meta_p = h("p", "class='muted'", &format!("Dict: {} | Inst: {} (PATCH: {}) | {}", smask.dict.len(), smask.instructions.len(), patch_cnt, link(&format!("/raw/{}", version), "Download stream")));
    let mut out = h("div", "class='card'", &format!("{}{}", title_h, meta_p));

    if n_magic == 8 && &magic == crate::dag::DAG_MAGIC {
        let mut root_h = [0u8; 32];
        pipe_r.read_exact(&mut root_h)?;
        let _ = prod.join();
        let index = crate::load_index(repo)?;
        let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;
        let entries = crate::dag::parse_tree_node(&mmap, &index, &root_h)?;
        let mut rows = tr(&["Entry".into(), "Type".into(), "Size".into()], true);
        for e in entries {
            let kind = if e.is_dir { "DIR (Merkle)" } else { "FILE (Merkle)" };
            rows.push_str(&tr(&[esc(&e.name), kind.into(), format!("{} B", e.size)], false));
        }
        out.push_str(&h("div", "class='card'", &format!("{}{}", h("h4", "", "Merkle DAG Root"), h("table", "", &rows))));
    } else if n_magic == 8 && &magic == TREE_MAGIC {
        let (files, selected) = inspect_tree_stream(&mut pipe_r, file_filter, 65536)?;
        let _ = prod.join();
        if let Some((tf, fsize, content)) = selected {
            let text = String::from_utf8_lossy(&content);
            let hdr = h("h4", "", &format!("{} ({} B) &middot; {}", esc(&tf), fsize, link(&format!("/v/{}", version), "back")));
            out.push_str(&h("div", "class='card'", &format!("{}{}", hdr, h("pre", "", &esc(&text)))));
            return Ok(render_layout(&format!("v{} / {}", version, tf), None, &out));
        }
        let mut rows = tr(&["File".into(), "Size".into()], true);
        for (p, sz) in &files {
            rows.push_str(&tr(&[link(&format!("/v/{}?file={}", version, url_encode(p)), &esc(p)), format!("{} B", sz)], false));
        }
        out.push_str(&h("div", "class='card'", &format!("{}{}", h("h4", "", "Directory Tree"), h("table", "", &rows))));
    } else {
        let mut prev_buf = Vec::with_capacity(8192);
        prev_buf.extend_from_slice(&magic[..n_magic]);
        io::copy(&mut pipe_r.by_ref().take(8192usize.saturating_sub(n_magic) as u64), &mut prev_buf)?;
        io::copy(&mut pipe_r, &mut io::sink())?;
        let _ = prod.join();
        let preview = String::from_utf8_lossy(&prev_buf);
        out.push_str(&h("div", "class='card'", &format!("{}{}", h("h4", "", "Raw Stream Preview (first 8 KB)"), h("pre", "", &esc(&preview)))));
    }
    Ok(render_layout(&format!("v{}", version), None, &out))
}
fn redirect(stream: &mut TcpStream, loc: &str) -> io::Result<()> {
let resp = format!("HTTP/1.1 303 See Other\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", loc);
stream.write_all(resp.as_bytes())?;
stream.flush()
}
fn redirect_msg(stream: &mut TcpStream, base: &str, res: io::Result<String>) -> io::Result<()> {
let msg = match res { Ok(m) => m, Err(e) => format!("Error: {}", e) };
redirect(stream, &format!("{}?msg={}", base, url_encode(&msg)))
}
fn handle_client(repo: &Path, mut stream: TcpStream) -> io::Result<()> {
let mut reader = BufReader::new(stream.try_clone()?);
let mut req_line = String::new();
if reader.read_line(&mut req_line)? == 0 { return Ok(()); }
let mut parts = req_line.split_whitespace();
let method = parts.next().unwrap_or("GET");
let raw_target = parts.next().unwrap_or("/");
let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
let mut content_len = 0usize;
loop {
let mut line = String::new();
reader.read_line(&mut line)?;
let t = line.trim();
if t.is_empty() { break; }
if let Some((k, v)) = t.split_once(':') {
if k.eq_ignore_ascii_case("Content-Length") {
content_len = parse_u32(v).unwrap_or(0) as usize;
}
}
}
if method == "POST" {
let mut body_bytes = vec![0u8; content_len];
reader.read_exact(&mut body_bytes)?;
let form = parse_form(&String::from_utf8_lossy(&body_bytes));
let refs = Refs::load(repo).unwrap_or(Refs { head: "main".into(), branches: Default::default(), tags: Default::default() });
match path {
"/action/snap" => {
let input_str = form.get("input").map(|s| s.trim()).unwrap_or("");
let msg = form.get("message").map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("web snapshot");
let base_str = form.get("base").map(|s| s.trim()).filter(|s| !s.is_empty());
let res = (|| -> io::Result<String> {
let base_ver = match base_str { Some(b) => Some(refs.resolve(b)?), None => None };
let p = PathBuf::from(input_str);
let v = if p.is_dir() {
let (pipe_r, mut pipe_w) = io::pipe()?;
let dir_p = p.clone();
let feeder = std::thread::spawn(move || -> io::Result<()> {
let mut bw = BufWriter::new(&mut pipe_w);
crate::tree::stream_dir(&dir_p, &mut bw)
});
let ver = crate::ingest_stream(repo, pipe_r, base_ver, msg)?;
feeder.join().map_err(|_| io::Error::new(io::ErrorKind::Other, "Thread failed"))??;
ver
} else {
crate::ingest_stream(repo, File::open(&p)?, base_ver, msg)?
};
Ok(format!("Recorded epoch v{}", v))
})();
return redirect_msg(&mut stream, "/", res);
}
"/action/branch" => {
let res = if let Some(name) = form.get("name").filter(|s| !s.trim().is_empty()) {
let sw = form.get("switch").map(|v| v == "1").unwrap_or(false);
crate::refs::cmd_branch(repo, Some(name.trim().to_string()), sw).map(|_| format!("Updated branch '{}'", name.trim()))
} else { Ok("Branch name required".into()) };
return redirect_msg(&mut stream, "/ops", res);
}
"/action/tag" => {
let res = if let Some(name) = form.get("name").filter(|s| !s.trim().is_empty()) {
let rev = form.get("rev").filter(|s| !s.trim().is_empty()).cloned();
crate::refs::cmd_tag(repo, Some(name.trim().to_string()), rev).map(|_| format!("Created tag '{}'", name.trim()))
} else { Ok("Tag name required".into()) };
return redirect_msg(&mut stream, "/ops", res);
}
"/action/merge" => {
let src = form.get("source").map(|s| s.trim()).unwrap_or("");
let strat = form.get("strategy").map(|s| s.trim()).filter(|s| !s.is_empty());
let res = crate::cmd_merge(repo, &refs, src, strat).map(|_| format!("Merged '{}' into {}", src, refs.head));
return redirect_msg(&mut stream, "/ops", res);
}
"/action/rebase" => {
let rev = form.get("rev").map(|s| s.trim()).unwrap_or("");
let onto = form.get("onto").map(|s| s.trim()).unwrap_or("");
let res = (|| -> io::Result<String> {
let (v, o) = (refs.resolve(rev)?, refs.resolve(onto)?);
crate::cmd_rebase(repo, v, o)?;
Ok(format!("Rebased v{} onto v{}", v, o))
})();
return redirect_msg(&mut stream, "/ops", res);
}
"/action/checkout" => {
let rev = form.get("rev").map(|s| s.trim()).unwrap_or("HEAD");
let out = form.get("output").map(|s| s.trim()).unwrap_or("");
let res = (|| -> io::Result<String> {
let v = refs.resolve(rev)?;
crate::cmd_checkout(repo, rev, v, Path::new(out))?;
Ok(format!("Checked out {} (v{}) to {}", rev, v, out))
})();
return redirect_msg(&mut stream, "/ops", res);
}
"/action/import-git" => {
let gp = form.get("git_repo").map(|s| s.trim()).unwrap_or("");
let res = crate::cmd_import_git(repo, Path::new(gp)).map(|_| format!("Imported Git from {}", gp));
return redirect_msg(&mut stream, "/ops", res);
}
"/action/push" => {
let remote = form.get("remote").map(|s| s.trim()).unwrap_or("");
let rev = form.get("rev").map(|s| s.trim()).unwrap_or("HEAD");
let res = (|| -> io::Result<String> {
let v = refs.resolve(rev)?;
crate::net::cmd_push(repo, remote, v)?;
Ok(format!("Pushed v{} to {}", v, remote))
})();
return redirect_msg(&mut stream, "/settings", res);
}
"/action/pull" => {
let remote = form.get("remote").map(|s| s.trim()).unwrap_or("");
let ver = form.get("version").and_then(|s| parse_u32(s)).unwrap_or(1);
let res = crate::net::cmd_pull_parallel(repo, remote, ver, 4).map(|_| format!("Pulled v{} from {}", ver, remote));
return redirect_msg(&mut stream, "/settings", res);
}
"/action/desc" => {
if let Some(d) = form.get("desc") { let _ = fs::write(repo.join("description.txt"), d.trim()); }
return redirect_msg(&mut stream, "/settings", Ok("Description saved".into()));
}
"/action/gc" => {
let res = crate::cmd_gc(repo).map(|_| "Garbage collection completed".into());
return redirect_msg(&mut stream, "/settings", res);
}
"/action/init" => {
let res = crate::cmd_init(repo).map(|_| "CAS repository initialized".into());
return redirect_msg(&mut stream, "/settings", res);
}
_ => return redirect(&mut stream, "/"),
}
}
let q_map = parse_form(query);
let status = q_map.get("msg").map(|s| s.as_str());
if let Some(ver_str) = path.strip_prefix("/raw/") {
if let Some(v) = parse_u32(ver_str) {
let mut body = Vec::new();
if crate::stream_to_writer(repo, v, &mut body).is_ok() {
let header = format!(
"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=v{}.bin\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
v, body.len()
);
stream.write_all(header.as_bytes())?;
stream.write_all(&body)?;
return stream.flush();
}
}
}
let html_res = if path == "/" {
page_index(repo, status)
} else if path == "/timeline" { page_timeline(repo, status) } else if path == "/diff" {
page_diff_view(repo, query, status)
} else if path == "/ops" {
page_ops(repo, status)
} else if path == "/settings" {
page_settings(repo, status)
} else if let Some(ver_str) = path.strip_prefix("/v/") {
let fp = q_map.get("file").map(|s| s.as_str());
parse_u32(ver_str)
.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Bad version"))
.and_then(|v| page_epoch(repo, v, fp))
} else {
Ok(render_layout("404", None, &h("div", "class='card'", "404 Not Found")))
};
let body = html_res.unwrap_or_else(|e| render_layout("Error", None, &h("div", "class='card'", &esc(&e.to_string()))));
let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
stream.write_all(header.as_bytes())?;
stream.write_all(body.as_bytes())?;
stream.flush()
}
pub fn cmd_web(repo: &Path, port: u16) -> io::Result<()> {
let addr = format!("127.0.0.1:{}", port);
let listener = TcpListener::bind(&addr)?;
eprintln!("[smk] full-featured web UI running at http://127.0.0.1:{} (Ctrl+C to stop)", port);
for stream in listener.incoming().flatten() {
let _ = handle_client(repo, stream);
}
Ok(())
}










