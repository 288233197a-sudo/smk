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
    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&project).arg("-m").arg("initial").status().unwrap().success());

    let clean = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).arg("status").output().unwrap();
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));
    assert!(String::from_utf8_lossy(&clean.stdout).contains("working tree clean"));
    let clean_short = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["status", "--short"]).output().unwrap();
    assert!(clean_short.status.success());
    assert!(clean_short.stdout.is_empty(), "{}", String::from_utf8_lossy(&clean_short.stdout));
    let clean_porcelain = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["status", "--porcelain"]).output().unwrap();
    assert!(clean_porcelain.status.success());
    assert!(clean_porcelain.stdout.is_empty(), "{}", String::from_utf8_lossy(&clean_porcelain.stdout));

    let history = Command::new(bin).arg("--repo").arg(&repo).args(["log", "--oneline", "-n", "1"]).output().unwrap();
    assert!(history.status.success(), "{}", String::from_utf8_lossy(&history.stderr));
    assert!(String::from_utf8_lossy(&history.stdout).contains("initial"));

    fs::write(project.join("README.md"), b"SMK changed CLI!!\n").unwrap();
    fs::write(project.join("untracked.txt"), b"new file").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("README.md", project.join("shortcut")).unwrap();
    let dirty = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).arg("status").arg("--short").output().unwrap();
    let dirty_text = String::from_utf8_lossy(&dirty.stdout);
    assert!(dirty.status.success(), "{}", String::from_utf8_lossy(&dirty.stderr));
    assert!(dirty_text.contains(" M README.md"), "{dirty_text}");
    assert!(dirty_text.contains("?? untracked.txt"), "{dirty_text}");
    assert!(!dirty_text.contains("On branch"), "{dirty_text}");
    assert!(!dirty_text.contains("Untracked files:"), "{dirty_text}");
    #[cfg(unix)]
    assert!(dirty_text.contains("?? shortcut"), "{dirty_text}");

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

    assert!(Command::new(bin).arg("--repo").arg(&repo).arg("snap").arg(&project).arg("-m").arg("second").status().unwrap().success());
    let diff_status = Command::new(bin).arg("--repo").arg(&repo).args(["diff", "v1", "v2", "--name-status"]).output().unwrap();
    assert!(diff_status.status.success(), "{}", String::from_utf8_lossy(&diff_status.stderr));
    let diff_status_text = String::from_utf8_lossy(&diff_status.stdout);
    assert!(diff_status_text.contains("M\tREADME.md"), "{diff_status_text}");
    assert!(diff_status_text.contains("A\tuntracked.txt"), "{diff_status_text}");

    let diff_names = Command::new(bin).arg("--repo").arg(&repo).args(["diff", "v1", "v2", "--name-only"]).output().unwrap();
    assert!(diff_names.status.success(), "{}", String::from_utf8_lossy(&diff_names.stderr));
    let diff_names_text = String::from_utf8_lossy(&diff_names.stdout);
    assert!(diff_names_text.lines().any(|line| line == "README.md"), "{diff_names_text}");
    assert!(!diff_names_text.contains("M\t"), "{diff_names_text}");


    fs::write(project.join("README.md"), b"staged README\n").unwrap();
    fs::write(project.join("staged.txt"), b"staged new file\n").unwrap();
    let add = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["add", "README.md", "staged.txt"]).output().unwrap();
    assert!(add.status.success(), "{}", String::from_utf8_lossy(&add.stderr));
    let staged_status = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["status", "--short"]).output().unwrap();
    let staged_status_text = String::from_utf8_lossy(&staged_status.stdout);
    assert!(staged_status_text.contains("M README.md"), "{staged_status_text}");
    assert!(staged_status_text.contains("A staged.txt"), "{staged_status_text}");
    fs::write(project.join("README.md"), b"later unstaged edit\n").unwrap();
    let restore = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["restore", "README.md"]).output().unwrap();
    assert!(restore.status.success(), "{}", String::from_utf8_lossy(&restore.stderr));
    assert_eq!(fs::read(project.join("README.md")).unwrap(), b"staged README\n");
    fs::write(project.join("README.md"), b"later unstaged edit\n").unwrap();
    let staged_commit = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["commit", "-m", "staged snapshot"]).output().unwrap();
    assert!(staged_commit.status.success(), "{}", String::from_utf8_lossy(&staged_commit.stderr));
    let staged_readme = Command::new(bin).arg("--repo").arg(&repo).args(["cat-file", "HEAD", "README.md"]).output().unwrap();
    assert!(staged_readme.status.success(), "{}", String::from_utf8_lossy(&staged_readme.stderr));
    assert_eq!(staged_readme.stdout, b"staged README\n");
    let staged_new = Command::new(bin).arg("--repo").arg(&repo).args(["cat-file", "HEAD", "staged.txt"]).output().unwrap();
    assert!(staged_new.status.success());
    assert_eq!(staged_new.stdout, b"staged new file\n");
    let unstaged = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["status", "--short"]).output().unwrap();
    assert!(String::from_utf8_lossy(&unstaged.stdout).contains(" M README.md"));

    let remove = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["rm", "src/main.rs"]).output().unwrap();
    assert!(remove.status.success(), "{}", String::from_utf8_lossy(&remove.stderr));
    assert!(!project.join("src/main.rs").exists());
    let deletion_commit = Command::new(bin).current_dir(&project).arg("--repo").arg(&repo).args(["commit", "-m", "remove source"]).output().unwrap();
    assert!(deletion_commit.status.success(), "{}", String::from_utf8_lossy(&deletion_commit.stderr));
    let deleted = Command::new(bin).arg("--repo").arg(&repo).args(["cat-file", "HEAD", "src/main.rs"]).output().unwrap();
    assert!(!deleted.status.success());

    let _ = fs::remove_dir_all(&ws);
}
