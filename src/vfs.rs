use crate::dag::{parse_tree_node, read_virtual_file, DAG_MAGIC};
use crate::refs::Refs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;

fn url_decode_path(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn handle_dav(repo: &Path, root_hash: &[u8; 32], mut stream: TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req = String::new();
    if reader.read_line(&mut req)? == 0 {
        return Ok(());
    }
    let mut parts = req.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_path = parts.next().unwrap_or("/");
    let clean_url = raw_path.split('?').next().unwrap_or("/");
    let decoded = url_decode_path(clean_url);
    let rel = decoded.trim_matches('/');

    let mut range_hdr: Option<(u64, Option<u64>)> = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.eq_ignore_ascii_case("Range") {
                if let Some(r) = v.trim().strip_prefix("bytes=") {
                    if let Some((s, e)) = r.split_once('-') {
                        if let Ok(start) = s.parse::<u64>() {
                            let end = e.parse::<u64>().ok();
                            range_hdr = Some((start, end));
                        }
                    }
                }
            }
        }
    }

    if method == "OPTIONS" {
        let resp = "HTTP/1.1 200 OK\r\nAllow: OPTIONS, GET, HEAD, PROPFIND\r\nDAV: 1\r\nAccept-Ranges: bytes\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes())?;
        return stream.flush();
    }

    let index = crate::load_index(repo)?;
    let mmap = crate::map_pack(repo)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "Empty cas.pack"))?;

    // Resolve target node in Merkle DAG
    let mut cur_hash = *root_hash;
    let mut is_dir = true;
    let mut file_size = 0u64;

    if !rel.is_empty() {
        let segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        for (i, seg) in segs.iter().enumerate() {
            let entries = parse_tree_node(&mmap, &index, &cur_hash)?;
            match entries.into_iter().find(|e| e.name == *seg) {
                Some(entry) => {
                    cur_hash = entry.hash;
                    is_dir = entry.is_dir;
                    file_size = entry.size;
                    if i + 1 < segs.len() && !is_dir {
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                        return stream.flush();
                    }
                }
                None => {
                    stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                    return stream.flush();
                }
            }
        }
    }

    if method == "PROPFIND" {
        let open = 60 as char;
        let close = 62 as char;
        let mut xml = format!("{open}?xml version=\"1.0\" encoding=\"utf-8\"?{close}{open}D:multistatus xmlns:D=\"DAV:\"{close}");
        let href = if rel.is_empty() { "/".to_string() } else { format!("/{}/", rel) };
        xml.push_str(&format!(
            "{open}D:response{close}{open}D:href{close}{}{open}/D:href{close}{open}D:propstat{close}{open}D:prop{close}{open}D:resourcetype{close}{}{open}/D:resourcetype{close}{open}D:getcontentlength{close}{}{open}/D:getcontentlength{close}{open}/D:prop{close}{open}D:status{close}HTTP/1.1 200 OK{open}/D:status{close}{open}/D:propstat{close}{open}/D:response{close}",
            xml_esc(&href),
            if is_dir { format!("{open}D:collection/{close}") } else { String::new() },
            file_size
        ));

        if is_dir {
            if let Ok(entries) = parse_tree_node(&mmap, &index, &cur_hash) {
                for e in entries {
                    let child_href = if rel.is_empty() {
                        format!("/{}{}", e.name, if e.is_dir { "/" } else { "" })
                    } else {
                        format!("/{}/{}{}", rel, e.name, if e.is_dir { "/" } else { "" })
                    };
                    xml.push_str(&format!(
                        "{open}D:response{close}{open}D:href{close}{}{open}/D:href{close}{open}D:propstat{close}{open}D:prop{close}{open}D:resourcetype{close}{}{open}/D:resourcetype{close}{open}D:getcontentlength{close}{}{open}/D:getcontentlength{close}{open}/D:prop{close}{open}D:status{close}HTTP/1.1 200 OK{open}/D:status{close}{open}/D:propstat{close}{open}/D:response{close}",
                        xml_esc(&child_href),
                        if e.is_dir { format!("{open}D:collection/{close}") } else { String::new() },
                        e.size
                    ));
                }
            }
        }
        xml.push_str(&format!("{open}/D:multistatus{close}"));
        let hdr = format!(
            "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            xml.len()
        );
        stream.write_all(hdr.as_bytes())?;
        stream.write_all(xml.as_bytes())?;
        return stream.flush();
    }

    if is_dir {
        let msg = format!("SMK Virtual Filesystem: /{}", rel);
        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", msg.len());
        stream.write_all(hdr.as_bytes())?;
        stream.write_all(msg.as_bytes())?;
        return stream.flush();
    }

    let (start, len, status_line, content_range) = match range_hdr {
        Some((s, end_opt)) => {
            let e = end_opt.unwrap_or(file_size.saturating_sub(1)).min(file_size.saturating_sub(1));
            if file_size == 0 || s >= file_size || e < s {
                let err_hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    file_size
                );
                stream.write_all(err_hdr.as_bytes())?;
                return stream.flush();
            }
            let l = e - s + 1;
            (s, l, "HTTP/1.1 206 Partial Content", format!("Content-Range: bytes {}-{}/{}\r\n", s, e, file_size))
        }
        None => (0, file_size, "HTTP/1.1 200 OK", String::new()),
    };

    let hdr = format!(
        "{}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        status_line, content_range, len
    );
    stream.write_all(hdr.as_bytes())?;
    if method != "HEAD" && len > 0 {
        read_virtual_file(repo, root_hash, rel, start, Some(len), &mut stream)?;
    }
    stream.flush()
}

pub fn cmd_mount(repo: &Path, rev: &str, port: u16) -> io::Result<()> {
    let refs = Refs::load(repo)?;
    let ver = refs.resolve(rev)?;
    let mut desc = Vec::new();
    crate::stream_to_writer(repo, ver, &mut desc)?;
    if desc.len() != 40 || &desc[..8] != DAG_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "smk mount requires a Merkle DAG directory epoch"));
    }
    let mut root_hash = [0u8; 32];
    root_hash.copy_from_slice(&desc[8..40]);

    let listener = TcpListener::bind(format!("127.0.0.1:{}", port))?;
    eprintln!("[smk] Virtual Filesystem (WebDAV/HTTP Range) mounted for {} (v{}) at http://127.0.0.1:{}", rev, ver, port);
    eprintln!("[smk] Windows Explorer mount: net use Z: http://127.0.0.1:{}", port);
    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(30)));
        let repo_c = repo.to_path_buf();
        std::thread::spawn(move || {
            let _ = handle_dav(&repo_c, &root_hash, stream);
        });
    }
    Ok(())
}


