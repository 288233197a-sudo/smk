use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPO: &str = "288233197a-sudo/smk";
const API: &str = "https://api.github.com/repos/288233197a-sudo/smk/releases/latest";

fn err(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Other, message.into())
}

fn run_curl(args: &[&std::ffi::OsStr]) -> io::Result<std::process::Output> {
    Command::new("curl")
        .args(args)
        .output()
        .map_err(|e| err(format!("Cannot run curl: {e}. Install curl and retry.")))
}

fn latest_release() -> io::Result<(String, String)> {
    let output = run_curl(&[
        std::ffi::OsStr::new("--fail"),
        std::ffi::OsStr::new("--location"),
        std::ffi::OsStr::new("--silent"),
        std::ffi::OsStr::new("--show-error"),
        std::ffi::OsStr::new("--header"),
        std::ffi::OsStr::new("Accept: application/vnd.github+json"),
        std::ffi::OsStr::new(API),
    ])?;
    if !output.status.success() {
        return Err(err(format!("GitHub Releases API request failed: {}", String::from_utf8_lossy(&output.stderr).trim())));
    }
    let body = String::from_utf8(output.stdout).map_err(|_| err("GitHub returned non-UTF-8 JSON"))?;
    let tag = json_string_after(&body, "\"tag_name\"")
        .ok_or_else(|| err("GitHub response does not contain tag_name"))?;
    let asset = asset_name()?;
    let marker = format!("\"name\": \"{}\"", asset);
    let at = body.find(&marker).ok_or_else(|| err(format!("Release {tag} has no asset for this platform ({asset})")))?;
    let tail = &body[at + marker.len()..];
    let url = json_string_after(tail, "\"browser_download_url\"")
        .ok_or_else(|| err(format!("Release asset {asset} has no download URL")))?;
    Ok((tag, url))
}

fn json_string_after<'a>(input: &'a str, key: &str) -> Option<String> {
    let pos = input.find(key)?;
    let rest = input[pos + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(match ch { 'n' => '\n', 'r' => '\r', 't' => '\t', other => other });
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn asset_name() -> io::Result<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => Ok("smk-windows-x86_64.exe"),
        ("linux", "x86_64") => Ok("smk-linux-x86_64"),
        ("macos", "aarch64") => Ok("smk-macos-aarch64"),
        (os, arch) => Err(err(format!("No official SMK release asset for {os}/{arch}"))),
    }
}

fn version_tuple(value: &str) -> Option<Vec<u64>> {
    value.trim_start_matches('v').split('.').map(|part| part.parse().ok()).collect()
}

fn download(url: &str, path: &Path) -> io::Result<()> {
    let output = Command::new("curl")
        .arg("--fail").arg("--location").arg("--silent").arg("--show-error")
        .arg("--max-time").arg("300").arg("--output").arg(path).arg(url)
        .output().map_err(|e| err(format!("Cannot run curl: {e}")))?;
    if !output.status.success() {
        let _ = fs::remove_file(path);
        return Err(err(format!("Binary download failed: {}", String::from_utf8_lossy(&output.stderr).trim())));
    }
    Ok(())
}

pub fn run(check: bool, cargo: bool) -> io::Result<()> {
    if cargo {
        println!("[smk] Updating from GitHub source with Cargo...");
        let status = Command::new("cargo")
            .args(["install", "--git", "https://github.com/288233197a-sudo/smk", "--force"])
            .status()
            .map_err(|e| err(format!("Cannot run Cargo: {e}")))?;
        if !status.success() { return Err(err("cargo install failed")); }
        return Ok(());
    }

    let current = env!("CARGO_PKG_VERSION");
    let (tag, url) = latest_release()?;
    let latest = tag.trim_start_matches('v');
    let is_newer = match (version_tuple(current), version_tuple(latest)) {
        (Some(a), Some(b)) => b > a,
        _ => return Err(err(format!("Cannot compare current version {current} with release tag {tag}"))),
    };
    println!("[smk] Current version: {current}");
    println!("[smk] Latest release:  {latest}");
    if !is_newer {
        println!("[smk] Already up to date.");
        return Ok(());
    }
    if check {
        println!("[smk] Update available. Run 'smk update' to install it.");
        return Ok(());
    }

    let executable = env::current_exe()?;
    let parent = executable.parent().ok_or_else(|| err("Cannot determine executable directory"))?;
    let file_name = executable.file_name().ok_or_else(|| err("Cannot determine executable name"))?;
    let temp_name = format!(".smk-update-{}-{}", std::process::id(), file_name.to_string_lossy());
    let temp_path = parent.join(temp_name);
    println!("[smk] Downloading {tag}...");
    download(&url, &temp_path)?;

    #[cfg(windows)]
    {
        let exe = executable.to_string_lossy().replace(''', "''");
        let tmp = temp_path.to_string_lossy().replace(''', "''");
        let script = format!(
            "$p={}; while (Get-Process -Id $p -ErrorAction SilentlyContinue) {{ Start-Sleep -Milliseconds 250 }}; Move-Item -LiteralPath '{}' -Destination '{}' -Force",
            std::process::id(), tmp, exe
        );
        Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|e| err(format!("Cannot start Windows replacement helper: {e}")))?;
        println!("[smk] Download complete. The updater will replace smk.exe after this process exits.");
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755))?;
        fs::rename(&temp_path, &executable)
            .map_err(|e| err(format!("Cannot replace {}: {e}", executable.display())))?;
        println!("[smk] Updated successfully. Restart SMK to use version {latest}.");
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err(err("Self-update is not supported on this platform"))
}
