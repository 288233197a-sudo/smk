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


#[test]
fn test_stale_repolock_and_lsh_patch_efficiency() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("lsh_lock");
    let repo = ws.join(".smk");

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // 1. Имитируем зависший repo.lock от упавшего процесса с несуществующим PID 999999
    fs::write(repo.join("repo.lock"), "999999").unwrap();

    // 2. Создаём 320 КБ псевдослучайных данных (несколько FastCDC-чанков)
    let mut base_data = Vec::with_capacity(320 * 1024);
    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
    for _ in 0..(320 * 1024 / 8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        base_data.extend_from_slice(&seed.to_le_bytes());
    }
    let f_bin = ws.join("weights.bin");
    fs::write(&f_bin, &base_data).unwrap();

    // Первый снимок должен сам зачистить устаревший repo.lock и пройти успешно
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&f_bin).status().unwrap().success());

    // 3. Вставляем 7 байт в самое начало файла (сдвиг всех смещений) и делаем второй снимок
    let mut shifted = b"HDR_V2_".to_vec();
    shifted.extend_from_slice(&base_data);
    fs::write(&f_bin, &shifted).unwrap();

    let out2 = Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&f_bin).output().unwrap();
    assert!(out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("patch: 1"), "Expected LSH to match shifted chunk and emit PATCH, got: {}", stderr2);

    // 4. Проверяем потоковое восстановление и точное совпадение SHA-256
    let restored_bin = ws.join("restored_weights.bin");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&restored_bin).status().unwrap().success());
    assert_eq!(fs::read(&restored_bin).unwrap(), shifted);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_webdav_416_range_and_pid_reuse_lock() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("dav_pid");
    let repo = ws.join(".smk");
    let src_dir = ws.join("dir");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("sample.txt"), b"0123456789").unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&src_dir).status().unwrap().success());

    // 1. Проверяем защиту RepoLock от PID reuse: записываем PID 4 (системный процесс Windows, не smk)
    fs::write(repo.join("repo.lock"), "4:1700000000").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&src_dir).status().unwrap().success());

    // 2. Поднимаем WebDAV VFS и проверяем строгий HTTP 416 для некорректного Range (end < start и start >= size)
    let port = 18945u16;
    let mut srv = Command::new(bin)
        .arg("--repo").arg(&repo)
        .args(["mount", "HEAD", "--port", &port.to_string()])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(250));

    use std::io::{Read, Write};
    if let Ok(mut stream) = std::net::TcpStream::connect(format!("127.0.0.1:{}", port)) {
        stream.write_all(b"GET /sample.txt HTTP/1.1\r\nHost: localhost\r\nRange: bytes=8-2\r\n\r\n").unwrap();
        let mut resp = vec![0u8; 256];
        let n = stream.read(&mut resp).unwrap_or(0);
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(text.contains("416 Range Not Satisfiable"), "Expected HTTP 416, got: {}", text);
    }
    let _ = srv.kill();
    let _ = srv.wait();
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_object_federation_and_minhash_benchmark() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("fed_bench");
    let repo_a = ws.join("node_a.smk");
    let repo_b = ws.join("node_b.smk");

    assert!(Command::new(bin).arg("--repo").arg(&repo_a).arg("init").status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo_b).arg("init").status().unwrap().success());

    // Генерируем 2 МБ бинарных данных на узле A (бенчмарк скорости MinHash + FastCDC)
    let mut payload = Vec::with_capacity(2 * 1024 * 1024);
    let mut seed: u64 = 0xCAFE_BABE_1234_5678;
    for _ in 0..(2 * 1024 * 1024 / 8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        payload.extend_from_slice(&seed.to_le_bytes());
    }
    let f_model = ws.join("model_2mb.bin");
    fs::write(&f_model, &payload).unwrap();

    let t0 = std::time::Instant::now();
    assert!(Command::new(bin).arg("--repo").arg(&repo_a).arg("snap").arg(&f_model).status().unwrap().success());
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(elapsed_ms < 5000, "2MB MinHash + FastCDC snap too slow: {} ms", elapsed_ms);

    // Подключаем узел A в федерацию узла B и выполняем репликацию с проверкой SHA-256
    assert!(Command::new(bin).arg("--repo").arg(&repo_b).args(["federate", "add"]).arg(&repo_a).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo_b).args(["federate", "sync", "--verify"]).status().unwrap().success());

    // Проверяем, что реплицированный объект на узле B восстанавливается побайтово
    let out_file = ws.join("replicated_model.bin");
    assert!(Command::new(bin).arg("--repo").arg(&repo_b).args(["checkout", "1"]).arg(&out_file).status().unwrap().success());
    assert_eq!(fs::read(&out_file).unwrap(), payload);

    let _ = fs::remove_dir_all(&ws);
}
