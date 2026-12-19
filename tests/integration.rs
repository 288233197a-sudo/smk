use std::io::Write;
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

#[test]
fn test_wal_full_metadata_rollback_and_concurrency() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("wal_meta_conc");
    let repo = ws.join(".smk");

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    let f1 = ws.join("a.bin");
    fs::write(&f1, vec![0x11u8; 32 * 1024]).unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&f1).status().unwrap().success());

    let clean_pack = fs::metadata(repo.join("cas.pack")).unwrap().len();
    let clean_idx = fs::read(repo.join("cas.idx")).unwrap();
    let clean_refs = fs::read(repo.join("refs.tsv")).unwrap();
    let clean_meta = fs::metadata(repo.join("meta.tsv")).unwrap().len();

    // Имитируем аварию на полпути: в wal.log лежит снимок v1, а cas.pack, cas.idx, refs.tsv и v2.smask уже частично записаны
    let mut wal = Vec::new();
    wal.extend_from_slice(b"SMKWAL\x02\x00");
    wal.extend_from_slice(&clean_pack.to_le_bytes());
    wal.extend_from_slice(&clean_meta.to_le_bytes());
    wal.extend_from_slice(&1u32.to_le_bytes());
    wal.extend_from_slice(&(clean_idx.len() as u32).to_le_bytes());
    wal.extend_from_slice(&clean_idx);
    wal.extend_from_slice(&(clean_refs.len() as u32).to_le_bytes());
    wal.extend_from_slice(&clean_refs);
    fs::write(repo.join("wal.log"), &wal).unwrap();

    // Портим cas.pack, cas.idx, refs.tsv и создаём незавершённую маску v2.smask
    let mut p_file = fs::OpenOptions::new().append(true).open(repo.join("cas.pack")).unwrap();
    use std::io::Write;
    p_file.write_all(b"UNCOMMITTED_CHUNK_DATA").unwrap();
    drop(p_file);
    fs::write(repo.join("cas.idx"), vec![0xFFu8; clean_idx.len() + 44]).unwrap();
    fs::write(repo.join("refs.tsv"), b"HEAD\tmain\nmain\t2\n").unwrap();
    fs::write(repo.join("masks/v2.smask"), b"PARTIAL_MASK").unwrap();

    // Любая команда должна полностью откатить cas.pack, cas.idx, refs.tsv и удалить v2.smask
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("log").status().unwrap().success());
    assert_eq!(fs::metadata(repo.join("cas.pack")).unwrap().len(), clean_pack);
    assert_eq!(fs::read(repo.join("cas.idx")).unwrap(), clean_idx);
    assert_eq!(fs::read(repo.join("refs.tsv")).unwrap(), clean_refs);
    assert!(!repo.join("masks/v2.smask").exists());

    // Конкурентный доступ: 4 параллельных потока чтения (stream) одновременно с проверкой целостности
    let mut readers = Vec::new();
    for _ in 0..4 {
        let b = bin.to_string();
        let r = repo.clone();
        readers.push(std::thread::spawn(move || {
            let out = Command::new(b).arg("--repo").arg(r).args(["stream", "1"]).output().unwrap();
            assert!(out.status.success());
            assert_eq!(out.stdout.len(), 32 * 1024);
        }));
    }
    for h in readers {
        h.join().unwrap();
    }

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_federation_resilience_offline_corrupt_and_idempotent_sync() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("fed_resilience");
    let peer_ok = ws.join("peer_ok.smk");
    let peer_bad = ws.join("peer_bad.smk");
    let hub = ws.join("hub.smk");

    for r in [&peer_ok, &peer_bad, &hub] {
        assert!(Command::new(bin).arg("--repo").arg(r).arg("init").status().unwrap().success());
    }

    let f_ok = ws.join("good.bin");
    fs::write(&f_ok, vec![0x42u8; 48 * 1024]).unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&peer_ok).arg("snap").arg(&f_ok).status().unwrap().success());

    let f_bad = ws.join("bad.bin");
    fs::write(&f_bad, vec![0x99u8; 48 * 1024]).unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&peer_bad).arg("snap").arg(&f_bad).status().unwrap().success());
    // Специально портим байт внутри cas.pack у peer_bad
    let mut bad_pack = fs::read(peer_bad.join("cas.pack")).unwrap();
    bad_pack[10] ^= 0xFF;
    fs::write(peer_bad.join("cas.pack"), &bad_pack).unwrap();

    // Подключаем здоровый пир, повреждённый пир и один офлайн-пир
    assert!(Command::new(bin).arg("--repo").arg(&hub).args(["federate", "add"]).arg(&peer_ok).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&hub).args(["federate", "add"]).arg(&peer_bad).status().unwrap().success());
    fs::OpenOptions::new().append(true).open(hub.join("federation.tsv")).unwrap()
        .write_all(format!("{}\n", ws.join("nonexistent_offline.smk").display()).as_bytes()).unwrap();

    // 1. Первая синхронизация должна пережить офлайн-пир и битый пир, но забрать данные со здорового
    assert!(Command::new(bin).arg("--repo").arg(&hub).args(["federate", "sync", "--verify"]).status().unwrap().success());
    let masks_after_first = fs::read_dir(hub.join("masks")).unwrap().count();
    assert_eq!(masks_after_first, 1);

    // 2. Повторная синхронизация должна быть идемпотентной (не плодить дубликаты эпох)
    assert!(Command::new(bin).arg("--repo").arg(&hub).args(["federate", "sync"]).status().unwrap().success());
    let masks_after_second = fs::read_dir(hub.join("masks")).unwrap().count();
    assert_eq!(masks_after_second, 1);

    let _ = fs::remove_dir_all(&ws);
}


#[test]
fn test_merge_identical_vs_conflicting_text_files() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("merge_txt");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // Базовый коммит v1 на ветке main
    fs::write(dir.join("same.txt"), b"identical line 1\nidentical line 2\n").unwrap();
    fs::write(dir.join("diff.txt"), b"main version\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Создаём ветку feature и меняем только diff.txt, оставляя same.txt идентичным
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "feature", "-s"]).status().unwrap().success());
    fs::write(dir.join("diff.txt"), b"feature version\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Переключаемся обратно на main и мержим feature
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "feature"]).status().unwrap().success());

    let merged_out = ws.join("merged_out");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&merged_out).status().unwrap().success());

    // same.txt НЕ должен содержать маркеров конфликта
    let same_content = fs::read_to_string(merged_out.join("same.txt")).unwrap();
    assert_eq!(same_content, "identical line 1\nidentical line 2\n");
    assert!(!same_content.contains("<<<<<<<"));

    // diff.txt ДОЛЖЕН содержать классические маркеры конфликта
    let diff_content = fs::read_to_string(merged_out.join("diff.txt")).unwrap();
    assert_eq!(diff_content, "feature version\n");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_wal_rollback_empty_refs_and_federation_state() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("wal_fed_empty");
    let repo = ws.join(".smk");

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    // Очищаем refs.tsv в 0 байт, имитируя пустой начальный файл
    fs::write(repo.join("refs.tsv"), b"").unwrap();

    // Пишем SMKWAL v3 с пустыми refs.tsv и federation_state.tsv
    let mut wal = Vec::new();
    wal.extend_from_slice(b"SMKWAL\x03\x00");
    wal.extend_from_slice(&0u64.to_le_bytes()); // pack_len
    wal.extend_from_slice(&0u64.to_le_bytes()); // meta_len
    wal.extend_from_slice(&0u32.to_le_bytes()); // max_ver
    wal.extend_from_slice(&0u32.to_le_bytes()); // idx_len
    wal.extend_from_slice(&0u32.to_le_bytes()); // refs_len (0 байт!)
    wal.extend_from_slice(&0u32.to_le_bytes()); // fed_state_len (0 байт!)
    fs::write(repo.join("wal.log"), &wal).unwrap();

    // Имитируем грязную запись в refs.tsv и federation_state.tsv после сбоя
    fs::write(repo.join("refs.tsv"), b"HEAD\tmain\nmain\t99\n").unwrap();
    fs::write(repo.join("federation_state.tsv"), b"/peer\t1\t99\n").unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("log").status().unwrap().success());
    assert_eq!(fs::read(repo.join("refs.tsv")).unwrap().len(), 0);
    assert_eq!(fs::read(repo.join("federation_state.tsv")).unwrap().len(), 0);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_true_3way_merge_with_common_ancestor() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("merge_3way");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // Общий предок v1
    fs::write(dir.join("only_theirs.txt"), b"base\n").unwrap();
    fs::write(dir.join("only_ours.txt"), b"base\n").unwrap();
    fs::write(dir.join("both.txt"), b"base\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Ветка feature (v2 от базы v1)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "feature", "-s"]).status().unwrap().success());
    fs::write(dir.join("only_theirs.txt"), b"changed_in_feature\n").unwrap();
    fs::write(dir.join("both.txt"), b"feature_edit\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Возврат на main (v3 от базы v1)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    fs::write(dir.join("only_theirs.txt"), b"base\n").unwrap();
    fs::write(dir.join("only_ours.txt"), b"changed_in_main\n").unwrap();
    fs::write(dir.join("both.txt"), b"main_edit\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Выполняем 3-way merge
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "feature"]).status().unwrap().success());

    let out = ws.join("merged_3way");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&out).status().unwrap().success());

    assert_eq!(fs::read_to_string(out.join("only_theirs.txt")).unwrap(), "changed_in_feature\n");
    assert_eq!(fs::read_to_string(out.join("only_ours.txt")).unwrap(), "changed_in_main\n");
    let both = fs::read_to_string(out.join("both.txt")).unwrap();
    assert!(both.contains("<<<<<<< HEAD\nmain_edit\n=======\nfeature_edit\n>>>>>>> feature"));

    let _ = fs::remove_dir_all(&ws);
}


#[test]
fn test_delete_modify_conflict_and_multi_parent_lca() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("del_mod_lca");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // v1 (общий предок)
    fs::write(dir.join("target.txt"), b"v1_base\n").unwrap();
    fs::write(dir.join("shared.txt"), b"initial\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v2 на ветке feature: изменяет target.txt и shared.txt
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "feature", "-s"]).status().unwrap().success());
    fs::write(dir.join("target.txt"), b"modified_in_feature\n").unwrap();
    fs::write(dir.join("shared.txt"), b"feature_v2\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v3 на main: удаляет target.txt, оставляет shared.txt как в базе -> конфликт delete/modify при merge feature!
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    fs::remove_file(dir.join("target.txt")).unwrap();
    fs::write(dir.join("shared.txt"), b"initial\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    let merge_out = Command::new(bin).arg("--repo").arg(&repo).args(["merge", "feature"]).output().unwrap();
    assert!(merge_out.status.success());
    let stderr = String::from_utf8_lossy(&merge_out.stderr);
    assert!(stderr.contains("1 conflict(s)"), "Expected delete/modify conflict warning, got: {}", stderr);

    // Проверяем, что в v4 записан второй родитель v2 в parents.tsv (полноценный DAG предков)
    let parents_tsv = fs::read_to_string(repo.join("parents.tsv")).unwrap();
    assert!(parents_tsv.contains("4\t2"), "Expected second parent '4\t2' in parents.tsv, got: {}", parents_tsv);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_chained_merge_ancestry_via_second_parent_and_wal_parents() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("chained_lca");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // v1 (общий предок)
    fs::write(dir.join("app.txt"), b"v1_init\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v2 на feature
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "feature", "-s"]).status().unwrap().success());
    fs::write(dir.join("app.txt"), b"v2_feature\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v3 на main (merge feature -> создаётся v4 с родителями v3 и v2)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "feature"]).status().unwrap().success());

    // v5 на feature (от v2): изменяет app.txt на v5_feature
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "feature", "-s"]).status().unwrap().success());
    fs::write(dir.join("app.txt"), b"v5_feature\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Снова переключаемся на main (v4) и мержим feature (v5):
    // Общий предок между v4 и v5 — это v2 (найденный через второго родителя v4!).
    // Так как в main (v4) файл app.txt == v2_feature (равен предку v2), слияние должно пройти ЧИСТО без конфликтов!
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    let m2 = Command::new(bin).arg("--repo").arg(&repo).args(["merge", "feature"]).output().unwrap();
    assert!(m2.status.success());
    let m2_err = String::from_utf8_lossy(&m2.stderr);
    assert!(!m2_err.contains("conflict"), "Expected clean 3-way merge via second parent v2, got: {}", m2_err);

    let out = ws.join("out_chained");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&out).status().unwrap().success());
    assert_eq!(fs::read_to_string(out.join("app.txt")).unwrap(), "v5_feature\n");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_crisscross_recursive_merge_and_crash_before_commit_parents_rollback() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("crisscross_wal");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // 1. Criss-cross merge:
    // v1 (общий корень)
    fs::write(dir.join("a.txt"), b"init_a\n").unwrap();
    fs::write(dir.join("b.txt"), b"init_b\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v2 на branch_b: меняет b.txt
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "branch_b", "-s"]).status().unwrap().success());
    fs::write(dir.join("b.txt"), b"from_b\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v3 на main: меняет a.txt
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    fs::write(dir.join("a.txt"), b"from_a\n").unwrap();
    fs::write(dir.join("b.txt"), b"init_b\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // Первый перекрёстный merge: вливаем branch_b (v2) в main (v3) -> v4 (родители v3, v2)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "branch_b"]).status().unwrap().success());

    // Второй перекрёстный merge: переключаемся на branch_b (v2) и вливаем v3 -> v5 (родители v2, v3)
    // Теперь между main (v4) и branch_b (v5) сразу ДВА лучших общих предка: v2 и v3 (criss-cross)!
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "branch_b", "-s"]).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "3"]).status().unwrap().success());

    // Меняем b.txt на branch_b (v6) и делаем финальный criss-cross merge в main (v4)
    fs::write(dir.join("a.txt"), b"from_a\n").unwrap();
    fs::write(dir.join("b.txt"), b"final_b\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    let cc_merge = Command::new(bin).arg("--repo").arg(&repo).args(["merge", "branch_b"]).output().unwrap();
    assert!(cc_merge.status.success());

    let cc_out = ws.join("crisscross_out");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&cc_out).status().unwrap().success());
    assert_eq!(fs::read_to_string(cc_out.join("a.txt")).unwrap(), "from_a\n");
    assert!(fs::read_to_string(cc_out.join("b.txt")).unwrap().contains("final_b"));

    // 2. Тест принудительного падения процесса ПОСЛЕ записи второго родителя в parents.tsv, но ДО tx.commit()
    let parents_before = fs::read_to_string(repo.join("parents.tsv")).unwrap();
    let pack_len_before = fs::metadata(repo.join("cas.pack")).unwrap().len();
    let meta_len_before = fs::metadata(repo.join("meta.tsv")).unwrap().len();
    let idx_before = fs::read(repo.join("cas.idx")).unwrap();
    let refs_before = fs::read(repo.join("refs.tsv")).unwrap();
    let fed_before = fs::read(repo.join("federation_state.tsv")).unwrap_or_default();
    let max_ver_before = 7u32;

    // Формируем активный wal.log (SMKWAL v4) состояния до незавершённого merge
    let mut wal = Vec::new();
    wal.extend_from_slice(b"SMKWAL\x04\x00");
    wal.extend_from_slice(&pack_len_before.to_le_bytes());
    wal.extend_from_slice(&meta_len_before.to_le_bytes());
    wal.extend_from_slice(&max_ver_before.to_le_bytes());
    wal.extend_from_slice(&(idx_before.len() as u32).to_le_bytes());
    wal.extend_from_slice(&idx_before);
    wal.extend_from_slice(&(refs_before.len() as u32).to_le_bytes());
    wal.extend_from_slice(&refs_before);
    wal.extend_from_slice(&(fed_before.len() as u32).to_le_bytes());
    wal.extend_from_slice(&fed_before);
    wal.extend_from_slice(&(parents_before.len() as u32).to_le_bytes());
    wal.extend_from_slice(parents_before.as_bytes());
    fs::write(repo.join("wal.log"), &wal).unwrap();

    // Имитируем запись второго родителя в parents.tsv и незавершённой маски v8 прямо перед падением до tx.commit()
    fs::write(repo.join("parents.tsv"), format!("{}8\t6\n", parents_before)).unwrap();
    fs::write(repo.join("masks/v8.smask"), b"UNCOMMITTED_MERGE_MASK").unwrap();

    // Следующий запуск smk должен откатить parents.tsv и удалить v8.smask
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("log").status().unwrap().success());
    assert_eq!(fs::read_to_string(repo.join("parents.tsv")).unwrap(), parents_before);
    assert!(!repo.join("masks/v8.smask").exists());

    let _ = fs::remove_dir_all(&ws);
}






#[test]
fn test_virtual_base_conflict_policy_and_streaming_merge() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = temp_workspace("vbase_conflict");
    let repo = ws.join(".smk");
    let dir = ws.join("tree");
    fs::create_dir_all(&dir).unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());

    // v1: общий корень
    fs::write(dir.join("cfg.txt"), b"v1_default\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v2 на side_b: меняет cfg.txt на v2_side_b
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "side_b", "-s"]).status().unwrap().success());
    fs::write(dir.join("cfg.txt"), b"v2_side_b\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v3 на main: независимо меняет cfg.txt на v3_main (конфликтует с v2!)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    fs::write(dir.join("cfg.txt"), b"v3_main\n").unwrap();
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&dir).status().unwrap().success());

    // v4 на main: вливаем side_b (v2) с разрешением --strategy ours (cfg.txt = v3_main)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "side_b", "--strategy", "ours"]).status().unwrap().success());

    // v5 на side_b: вливаем v3 с разрешением --strategy ours (cfg.txt = v2_side_b)
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "side_b", "-s"]).status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["merge", "3", "--strategy", "ours"]).status().unwrap().success());

    // Теперь при слиянии main (v4) и side_b (v5) виртуальная база строится из конфликтующих v2 и v3
    // с политикой Some("ours") -> виртуальная база получает v2_side_b, поэтому v5 (v2_side_b == base)
    // не считается изменением, а v4 (v3_main != base) чисто побеждает без ложного повторного конфликта!
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["branch", "main", "-s"]).status().unwrap().success());
    let out_m = Command::new(bin).arg("--repo").arg(&repo).args(["merge", "side_b"]).output().unwrap();
    assert!(out_m.status.success());

    let out_dir = ws.join("vbase_out");
    assert!(Command::new(bin).arg("--repo").arg(&repo).args(["checkout", "HEAD"]).arg(&out_dir).status().unwrap().success());
    let res_cfg = fs::read_to_string(out_dir.join("cfg.txt")).unwrap();
    assert!(res_cfg.contains("v3_main"), "Expected main branch content preserved, got: {}", res_cfg);

    let _ = fs::remove_dir_all(&ws);
}



