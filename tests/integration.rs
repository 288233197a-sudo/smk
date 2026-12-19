use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_workspace(name: &str) -> PathBuf {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("smk_test_{}_{}_{}", name, std::process::id(), ts));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_merkle_dag_dedup_and_virtual_read() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("dag");
    let repo = ws.join(".smk");
    let src_dir = ws.join("project");
    fs::create_dir_all(src_dir.join("sub")).unwrap();
    fs::write(src_dir.join("hello.txt"), b"0123456789ABCDEF_SMK_VFS_TEST").unwrap();
    fs::write(src_dir.join("sub/nested.txt"), b"nested merkle node payload").unwrap();

    // 1. Init & Snap v1
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["snap"]).arg(&src_dir).status().unwrap().success());

    // 2. Snap v2 identical -> 0 new bytes
    let out2 = Command::new(bin).arg("--repo").arg(&repo).args(["snap"]).arg(&src_dir).output().unwrap();
    assert!(out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("new: 0 B"), "Expected 0 new bytes, got: {}", stderr2);

    // 3. Virtual Filesystem range read (offset 17, len 12 -> "SMK_VFS_TEST")
    let read_out = Command::new(bin)
        .arg("--repo").arg(&repo)
        .args(["read", "HEAD", "hello.txt", "--offset", "17", "--len", "12"])
        .output()
        .unwrap();
    assert!(read_out.status.success(), "smk read failed: {}", String::from_utf8_lossy(&read_out.stderr));
    assert_eq!(read_out.stdout, b"SMK_VFS_TEST");

    // 4. Checkout & verify
    let restored = ws.join("restored");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&restored).status().unwrap().success());
    assert_eq!(fs::read(restored.join("sub/nested.txt")).unwrap(), b"nested merkle node payload");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_wal_crash_recovery_and_stats() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("wal");
    let repo = ws.join(".smk");
    let f1 = ws.join("data.bin");
    fs::write(&f1, vec![0xABu8; 64 * 1024]).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&f1).status().unwrap().success());

    let clean_len = fs::metadata(repo.join("cas.pack")).unwrap().len();
    // Simulate crashed uncommitted write
    fs::write(repo.join("wal.log"), clean_len.to_le_bytes()).unwrap();
    let mut pack = fs::OpenOptions::new().append(true).open(repo.join("cas.pack")).unwrap();
    use std::io::Write;
    pack.write_all(b"DIRTY_UNCOMMITTED_TAIL_DATA").unwrap();
    drop(pack);

    // Running stats should trigger WAL recovery and truncate dirty tail
    let st = Command::new(bin).arg("--repo").arg(&repo).arg("stats").output().unwrap();
    assert!(st.status.success());
    assert_eq!(fs::metadata(repo.join("cas.pack")).unwrap().len(), clean_len);
    assert!(!repo.join("wal.log").exists());

    let _ = fs::remove_dir_all(&ws);
}

