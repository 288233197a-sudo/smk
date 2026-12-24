use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn workspace() -> PathBuf {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let path = std::env::temp_dir().join(format!("smk_git_cli_{}_{}", std::process::id(), stamp));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn git_style_cli_and_zero_copy_file_paths() {
    let bin = env!("CARGO_BIN_EXE_smk");
    let ws = workspace();
    let repo = ws.join(".smk");
    let project = ws.join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("README.md"), b"SMK git-style CLI\n").unwrap();
    fs::write(project.join("src/main.rs"), b"fn main() {}\n").unwrap();

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("init").status().unwrap().success());
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("commit").arg(&project).arg("-m").arg("initial").status().unwrap().success());

    let clean = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).arg("status").output().unwrap();
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));
    assert!(String::from_utf8_lossy(&clean.stdout).contains("working tree clean"));

    fs::write(project.join("README.md"), b"SMK changed CLI!!\n").unwrap();
    fs::write(project.join("untracked.txt"), b"new file").unwrap();
    let dirty = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).arg("status").arg("--short").output().unwrap();
    let dirty_text = String::from_utf8_lossy(&dirty.stdout);
    assert!(dirty.status.success(), "{}", String::from_utf8_lossy(&dirty.stderr));
    assert!(dirty_text.contains(" M README.md"), "{dirty_text}");
    assert!(dirty_text.contains("?? untracked.txt"), "{dirty_text}");

    let switch = Command::new(bin).arg("--repo").arg(&repo).args(["switch", "-c", "feature"]).output().unwrap();
    assert!(switch.status.success(), "{}", String::from_utf8_lossy(&switch.stderr));
    let rev = Command::new(bin).arg("--repo").arg(&repo).args(["rev-parse", "HEAD"]).output().unwrap();
    assert!(rev.status.success());
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), "v1");

    let show = Command::new(bin).arg("--repo").arg(&repo).args(["show", "HEAD"]).output().unwrap();
    assert!(show.status.success());
    assert!(String::from_utf8_lossy(&show.stdout).contains("commit v1"));

    let tree = Command::new(bin).arg("--repo").arg(&repo).args(["ls-tree", "HEAD", "-r"]).output().unwrap();
    assert!(tree.status.success());
    assert!(String::from_utf8_lossy(&tree.stdout).contains("README.md"));

    let file = Command::new(bin).arg("--repo").arg(&repo).args(["cat-file", "HEAD", "README.md"]).output().unwrap();
    assert!(file.status.success(), "{}", String::from_utf8_lossy(&file.stderr));
    assert_eq!(file.stdout, b"SMK git-style CLI\n");

    let _ = fs::remove_dir_all(&ws);
}
