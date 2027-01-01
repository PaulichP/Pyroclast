// Shared native runtime helpers: where Pyroclast keeps its data, releases and checksums, and the minimal Linux HIP
// runtime that is downloaded once when no ROCm is installed. No external crates: downloads use the system's curl,
// archives are extracted with tar, and SHA-256 reuse the FIPS 180-4 implementation in src/ui/fetch.rs.
use crate::json::{q, J};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The repository releases are downloaded from. One line to switch to upstream later.
pub const DEFAULT_REPO: &str = "PaulichP/Pyroclast";
const RUNTIME_PREFIX: &str = "pyroclast-hip-runtime-";
const RUNTIME_SUFFIX: &str = "-linux-x86_64.tar.gz";

/// The repository used for releases: PYROCLAST_REPO, or DEFAULT_REPO.
pub fn default_repo() -> String {
    std::env::var("PYROCLAST_REPO").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_REPO.to_string())
}

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    { std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }
    #[cfg(not(windows))]
    { std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")) }
}

/// Where Pyroclast keeps its installed files, settings and logs:
/// Linux `${XDG_DATA_HOME:-$HOME/.local/share}/pyroclast`, Windows `%LOCALAPPDATA%\Pyroclast`.
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PYROCLAST_DATA_DIR").filter(|v| !v.is_empty()) { return PathBuf::from(d); }
    #[cfg(windows)]
    {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) { return PathBuf::from(d).join("Pyroclast"); }
        return home_dir().join("AppData").join("Local").join("Pyroclast");
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home_dir().join(".local").join("share"));
        base.join("pyroclast")
    }
}

/// Where the `pyroclast` launcher/link lives: Linux `$HOME/.local/bin`, Windows `%LOCALAPPDATA%\Pyroclast\bin`.
pub fn bin_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PYROCLAST_BIN_DIR").filter(|v| !v.is_empty()) { return PathBuf::from(d); }
    #[cfg(windows)]
    {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) { return PathBuf::from(d).join("Pyroclast").join("bin"); }
        return data_dir().join("bin");
    }
    #[cfg(not(windows))]
    { home_dir().join(".local").join("bin") }
}

/// The base URL of the release that has SHA256SUMS.txt and the archives: PYROCLAST_FEED, install.json's feed, or
/// `https://github.com/<repo>/releases/download/v<VERSION>`.
pub fn feed_url() -> String {
    if let Ok(f) = std::env::var("PYROCLAST_FEED") {
        let f = f.trim().trim_end_matches('/');
        if !f.is_empty() { return f.to_string(); }
    }
    if let Some(f) = install_meta().and_then(|m| m.feed).map(|f| f.trim().trim_end_matches('/').to_string()).filter(|f| !f.is_empty()) { return f; }
    release_feed(crate::VERSION)
}

/// `https://github.com/<repo>/releases/download/<TAG>`; a version without a leading v gets one.
pub fn release_feed(tag: &str) -> String {
    let t = tag.trim();
    let t = if t.starts_with('v') { t.to_string() } else { format!("v{t}") };
    format!("https://github.com/{}/releases/download/{t}", default_repo())
}

/// The feed for a specific tag: PYROCLAST_FEED overrides repository and version when set.
pub fn feed_url_for(tag: &str) -> String {
    if let Ok(f) = std::env::var("PYROCLAST_FEED") {
        let f = f.trim().trim_end_matches('/');
        if !f.is_empty() { return f.to_string(); }
    }
    release_feed(tag)
}

/// What install.json records about a managed installation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InstallMeta {
    pub version: Option<String>,
    pub repo: Option<String>,
    pub feed: Option<String>,
    pub target: Option<String>,
    pub asset: Option<String>,
    pub managed: bool,
}

/// Reads `<data_dir>/install.json`, or None when it is absent or unreadable.
pub fn install_meta() -> Option<InstallMeta> {
    let p = data_dir().join("install.json");
    let text = std::fs::read_to_string(p).ok()?;
    let j = J::parse(text.trim_start_matches('\u{feff}')).ok()?;
    let s = |k: &str| j.get(k).and_then(J::str).map(str::to_string).filter(|x| !x.is_empty());
    Some(InstallMeta { version: s("version"), repo: s("repo"), feed: s("feed"), target: s("target"), asset: s("asset"), managed: j.get("managed").is_some_and(J::is_true) })
}

/// Writes `<data_dir>/install.json`.
pub fn save_install_meta(m: &InstallMeta) -> Result<(), String> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let opt = |v: &Option<String>| v.as_ref().map_or("null".to_string(), |s| q(s));
    let body = format!("{{\n  \"version\": {},\n  \"repo\": {},\n  \"feed\": {},\n  \"target\": {},\n  \"asset\": {},\n  \"managed\": {}\n}}\n",
        opt(&m.version), opt(&m.repo), opt(&m.feed), opt(&m.target), opt(&m.asset), if m.managed { "true" } else { "false" });
    let file = dir.join("install.json");
    let tmp = dir.join(".install.json.new");
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|e| format!("{}: {e}", file.display()))
}

/// Archive and asset names must be ordinary file names: no separators, traversal, whitespace or option-like characters.
pub fn valid_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 || name.starts_with('.') || name.starts_with('-') || name.contains("..") { return false; }
    if name.contains('/') || name.contains('\\') || name.chars().any(|c| c.is_whitespace() || c.is_control()) { return false; }
    name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

fn valid_sha(s: &str) -> bool { s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) }

/// Parses SHA256SUMS.txt into (filename, lowercase sha256). Malformed or unsafe lines are ignored.
pub fn parse_sha256sums(text: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(name)) = (parts.next(), parts.next()) else { continue };
        if parts.next().is_some() || !valid_sha(sha) { continue; }
        let name = name.strip_prefix('*').unwrap_or(name);
        if !valid_filename(name) { continue; }
        out.push((name.to_string(), sha.to_ascii_lowercase()));
    }
    out
}

/// The release asset family of a RDNA chip: gfx1100 -> gfx110x, an unknown chip -> all.
pub fn chip_family(chip: &str) -> &'static str {
    let c = chip.trim().to_ascii_lowercase();
    let c = c.split(':').next().unwrap_or(&c);
    let n = c.strip_prefix("gfx").and_then(|s| s.parse::<u32>().ok());
    match n {
        Some(1030..=1032) => "gfx103x",
        Some(1100..=1103) => "gfx110x",
        Some(1150..=1153) => "gfx115x",
        Some(1200..=1201) => "gfx120x",
        _ => "all",
    }
}

/// The local AMD card's chip name, such as gfx1100, if the system says so (Linux sysfs/kfd).
pub fn detect_local_chip() -> Option<String> {
    crate::ui::pc::card().map(|c| c.chip).filter(|c| !c.is_empty())
}

/// Selects an archive from SHA256SUMS.txt: exact chip first, then family, then "all".
/// `prefix` is the part before the target (such as `pyroclast-v0.8.0-linux-x86_64-`) and `suffix` the rest.
#[allow(dead_code)]
pub fn select_asset(sums: &[(String, String)], prefix: &str, suffix: &str, chip: Option<&str>) -> Option<(String, String)> {
    select_asset_with_target(sums, prefix, suffix, chip).map(|(name, sha, _)| (name, sha))
}

fn select_asset_with_target(sums: &[(String, String)], prefix: &str, suffix: &str, chip: Option<&str>) -> Option<(String, String, String)> {
    let chip = chip.map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty());
    let family = chip_family(chip.as_deref().unwrap_or("")).to_string();
    let mut targets: Vec<String> = vec![];
    if let Some(c) = chip { targets.push(c); }
    if !targets.contains(&family) { targets.push(family); }
    if !targets.iter().any(|t| t == "all") { targets.push("all".to_string()); }
    for target in targets {
        let name = format!("{prefix}{target}{suffix}");
        if !valid_filename(&name) { continue; }
        if let Some((_, sha)) = sums.iter().find(|(n, _)| n == &name) { return Some((name, sha.clone(), target)); }
    }
    None
}

fn select_runtime_asset(sums: &[(String, String)], chip: Option<&str>) -> Option<(String, String)> {
    if let Some((name, sha, _)) = select_asset_with_target(sums, RUNTIME_PREFIX, RUNTIME_SUFFIX, chip) { return Some((name, sha)); }
    // Some releases name the runtime archive with a version instead of a target; accept it when it is the only one.
    let all: Vec<&(String, String)> = sums.iter().filter(|(n, _)| valid_filename(n) && n.starts_with(RUNTIME_PREFIX) && n.ends_with(RUNTIME_SUFFIX)).collect();
    if all.len() == 1 { return Some(all[0].clone()); }
    None
}

fn has_hip_lib_in(d: &Path) -> bool {
    #[cfg(windows)]
    {
        return d.join("bin").join("amdhip64_7.dll").exists() || d.join("amdhip64_7.dll").exists();
    }
    #[cfg(not(windows))]
    {
        ["lib", "lib64", "bin"].iter().any(|sub| {
            std::fs::read_dir(d.join(sub)).ok().is_some_and(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("libamdhip64.so")))
        })
    }
}

/// Where the HIP runtime would be loaded from: PYROCLAST_HIP, a ROCm folder found by hip::rocm_dir (including a
/// downloaded one in data_dir()/rocm), or a distribution's system library.
pub fn has_hip_runtime() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PYROCLAST_HIP").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if p.exists() { return Some(p); }
    }
    if let Some(d) = crate::hip::rocm_dir() {
        if has_hip_lib_in(&d) { return Some(d); }
    }
    // A managed runtime is still there even when PYROCLAST_ROCM points somewhere stale.
    let managed = data_dir().join("rocm");
    if has_hip_lib_in(&managed) { return Some(managed); }
    if let Some(p) = crate::ui::pc::other_runtime() { return Some(p); }
    #[cfg(not(windows))]
    {
        for d in ["/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib"] {
            if let Ok(rd) = std::fs::read_dir(d) {
                if let Some(p) = rd.flatten().map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("libamdhip64.so"))) { return Some(p); }
            }
        }
    }
    None
}

/// `<data_dir>/rocm/lib` when a managed minimal runtime is installed there, for LD_LIBRARY_PATH of child processes.
pub fn runtime_lib_env() -> Option<String> {
    let lib = data_dir().join("rocm").join("lib");
    let has = std::fs::read_dir(&lib).ok()?.flatten().any(|e| e.file_name().to_string_lossy().starts_with("libamdhip64.so"));
    has.then(|| lib.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn prepend_ld_library_path(lib: &Path) {
    let old = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
    let mut parts = vec![lib.to_path_buf()];
    parts.extend(std::env::split_paths(&old).filter(|p| p != lib));
    if let Ok(joined) = std::env::join_paths(parts) { std::env::set_var("LD_LIBRARY_PATH", joined); }
}

/// If the managed runtime is the one selected, put its lib folder into the environment for children to find too.
fn activate_managed_env() {
    let Some(lib) = runtime_lib_env() else { return };
    let Some(rocm) = Path::new(&lib).parent().map(Path::to_path_buf) else { return };
    let selected = std::env::var_os("PYROCLAST_ROCM").map(PathBuf::from).or_else(crate::hip::rocm_dir).is_some_and(|p| p == rocm);
    if !selected { return; }
    if std::env::var_os("PYROCLAST_ROCM").is_none() { std::env::set_var("PYROCLAST_ROCM", &rocm); }
    #[cfg(not(windows))]
    prepend_ld_library_path(Path::new(&lib));
}

/// Downloads `url` to `dest` and verifies its SHA-256; a file with another checksum is deleted and refused.
pub fn download_checked(url: &str, dest: &Path, expected_sha256: &str) -> Result<(), String> {
    let name = dest.file_name().and_then(|n| n.to_str()).ok_or_else(|| format!("{}: not a file name", dest.display()))?;
    if !valid_filename(name) { return Err(format!("refusing unsafe archive name '{name}'")); }
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if !valid_sha(&expected) { return Err(format!("invalid SHA-256 for {name}: '{expected_sha256}'")); }
    if let Some(par) = dest.parent() { std::fs::create_dir_all(par).map_err(|e| format!("{}: {e}", par.display()))?; }
    let _ = std::fs::remove_file(dest);
    if let Err(e) = crate::ui::fetch::download_to(url, dest, 1800) {
        let _ = std::fs::remove_file(dest);
        return Err(format!("downloading {name} failed: {e}"));
    }
    let got = crate::ui::fetch::sha256_file(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    if !got.eq_ignore_ascii_case(&expected) {
        let _ = std::fs::remove_file(dest);
        return Err(format!("SHA-256 mismatch for {name}: expected {expected}, got {got}; the download was deleted"));
    }
    Ok(())
}

fn safe_archive_path(p: &str) -> bool {
    if p.is_empty() || p.starts_with('/') || p.contains('\\') || p.contains('\0') { return false; }
    let rest = p.trim_start_matches("./");
    if rest.is_empty() { return true; }
    if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' { return false; }
    !rest.split('/').any(|c| c == ".." || c.is_empty() && !p.ends_with('/'))
}

/// Lists a tar.gz archive and rejects absolute paths and traversal before extracting it into `dest`.
pub(crate) fn safe_extract_tar_gz(archive: &Path, dest: &Path) -> Result<(), String> {
    let list = Command::new("tar").arg("-tzf").arg(archive).output().map_err(|e| format!("tar could not be started: {e}"))?;
    if !list.status.success() {
        return Err(format!("tar could not read {}: {}", archive.display(), String::from_utf8_lossy(&list.stderr).trim()));
    }
    let text = String::from_utf8(list.stdout).map_err(|_| format!("{} contains non-UTF-8 file names", archive.display()))?;
    let mut entries = 0;
    for line in text.lines() {
        let p = line.trim_end_matches('\r');
        if !safe_archive_path(p) { return Err(format!("archive {} contains an unsafe path: {p}", archive.display())); }
        entries += 1;
    }
    if entries == 0 { return Err(format!("archive {} is empty", archive.display())); }
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let ex = Command::new("tar").arg("-xzf").arg(archive).arg("-C").arg(dest).output().map_err(|e| format!("tar could not be started: {e}"))?;
    if !ex.status.success() {
        return Err(format!("tar could not extract {}: {}", archive.display(), String::from_utf8_lossy(&ex.stderr).trim()));
    }
    Ok(())
}

/// Checks that no HIP runtime is available and downloads and installs the minimal one on Linux.
/// Returns the runtime path when one exists or was installed; Ok(None) on other systems or when
/// PYROCLAST_NO_AUTO_RUNTIME=1.
pub fn ensure_hip_runtime() -> Result<Option<PathBuf>, String> {
    #[cfg(not(target_os = "linux"))]
    { return Ok(None); }
    #[cfg(target_os = "linux")]
    {
        activate_managed_env();
        if let Some(p) = has_hip_runtime() { return Ok(Some(p)); }
        if std::env::var("PYROCLAST_NO_AUTO_RUNTIME").map_or(false, |v| v.trim() == "1") { return Ok(None); }
        let feed = feed_url();
        let sums_url = format!("{}/SHA256SUMS.txt", feed.trim_end_matches('/'));
        let text = crate::ui::fetch::text(&sums_url).map_err(|e| format!(
            "HIP runtime (libamdhip64.so) not found, and the runtime list could not be read from {sums_url}: {e}\n\
             Install ROCm 10.2 in /opt/rocm, set PYROCLAST_ROCM to a ROCm folder, or set PYROCLAST_NO_AUTO_RUNTIME=1 to skip this download."))?;
        let sums = parse_sha256sums(&text);
        let chip = detect_local_chip();
        let (asset, sha) = select_runtime_asset(&sums, chip.as_deref()).ok_or_else(|| format!("no minimal HIP runtime archive for Linux was listed in {sums_url}"))?;
        eprintln!("HIP runtime (libamdhip64.so) not found; downloading minimal runtime {asset} ...");
        let data = data_dir();
        let tmp = data.join(".tmp");
        std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let archive = tmp.join(&asset);
        let url = format!("{}/{}", feed.trim_end_matches('/'), asset);
        download_checked(&url, &archive, &sha)?;
        let stage = tmp.join("rocm-stage");
        let _ = std::fs::remove_dir_all(&stage);
        std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
        let extracted = safe_extract_tar_gz(&archive, &stage);
        if let Err(e) = extracted { let _ = std::fs::remove_dir_all(&stage); let _ = std::fs::remove_file(&archive); return Err(e); }
        let staged_rocm = stage.join("rocm");
        let found = ["lib", "lib64", "bin"].iter().any(|sub| {
            std::fs::read_dir(staged_rocm.join(sub)).ok().is_some_and(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("libamdhip64.so")))
        });
        if !found {
            let _ = std::fs::remove_dir_all(&stage); let _ = std::fs::remove_file(&archive);
            return Err(format!("{asset} does not contain rocm/lib/libamdhip64.so*"));
        }
        let dest = data.join("rocm");
        let old = tmp.join("rocm-old");
        let _ = std::fs::remove_dir_all(&old);
        if dest.exists() { std::fs::rename(&dest, &old).map_err(|e| format!("{}: {e}", dest.display()))?; }
        if let Err(e) = std::fs::rename(&staged_rocm, &dest) {
            let _ = std::fs::rename(&old, &dest);
            let _ = std::fs::remove_dir_all(&stage); let _ = std::fs::remove_file(&archive);
            return Err(format!("{}: {e}", dest.display()));
        }
        let _ = std::fs::remove_dir_all(&stage);
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_file(&archive);
        std::env::set_var("PYROCLAST_ROCM", &dest);
        if let Some(lib) = runtime_lib_env() { prepend_ld_library_path(Path::new(&lib)); }
        eprintln!("HIP runtime installed in {}", dest.display());
        Ok(Some(dest))
    }
}

/// Called by main before GPU commands, serve and the UI. Returns an error with a clear explanation when no
/// runtime is available and the download failed.
pub fn ensure_for_run() -> Result<Option<PathBuf>, String> {
    let r = ensure_hip_runtime()?;
    activate_managed_env();
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn chip_families() {
        for (chip, want) in [("gfx1030", "gfx103x"), ("gfx1031", "gfx103x"), ("gfx1032", "gfx103x"), ("gfx1100", "gfx110x"), ("gfx1103", "gfx110x"), ("gfx1150", "gfx115x"), ("gfx1153", "gfx115x"), ("gfx1200", "gfx120x"), ("gfx1201", "gfx120x"),
            ("GFX1101", "gfx110x"), ("gfx1030:xnack-", "gfx103x"), ("gfx1036", "all"), ("gfx906", "all"), ("", "all"), ("nonsense", "all")] {
            assert_eq!(chip_family(chip), want, "{chip}");
        }
    }

    #[test] fn validates_file_names() {
        for ok in ["pyroclast-v0.8.0-linux-x86_64-gfx110x.tar.gz", "pyroclast-hip-runtime-all-linux-x86_64.tar.gz", "pyroclast_1.2.3+abc.zip", "a"] { assert!(valid_filename(ok), "{ok}"); }
        for bad in ["", ".", "..", "../x.tar.gz", "a/b.tar.gz", "a\\b.tar.gz", "a b.tar.gz", "a\tb", "-rf", ".hidden", "x..y", "a\0b", "ä.tar.gz"] { assert!(!valid_filename(bad), "{bad:?}"); }
    }

    #[test] fn parses_checksums() {
        let sha = "0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789abcdef";
        let text = format!("{sha}  pyroclast-v1-linux-x86_64-all.tar.gz\n# a comment\n\nnot a hash  file.tar.gz\n{sha} *pyroclast-hip-runtime-all-linux-x86_64.tar.gz\n{sha} ../evil.tar.gz\n{sha}  a/b.tar.gz\n");
        let got = parse_sha256sums(&text);
        assert_eq!(got, vec![
            ("pyroclast-v1-linux-x86_64-all.tar.gz".to_string(), sha.to_ascii_lowercase()),
            ("pyroclast-hip-runtime-all-linux-x86_64.tar.gz".to_string(), sha.to_ascii_lowercase()),
        ]);
    }

    #[test] fn selects_exact_then_family_then_all() {
        let mk = |n: &str| (n.to_string(), "a".repeat(64));
        let sums = vec![
            mk("pyroclast-v1-linux-x86_64-all.tar.gz"),
            mk("pyroclast-v1-linux-x86_64-gfx110x.tar.gz"),
            mk("pyroclast-v1-linux-x86_64-gfx1100.tar.gz"),
        ];
        let p = "pyroclast-v1-linux-x86_64-";
        assert_eq!(select_asset(&sums, p, ".tar.gz", Some("gfx1100")).unwrap().0, "pyroclast-v1-linux-x86_64-gfx1100.tar.gz");
        assert_eq!(select_asset(&sums, p, ".tar.gz", Some("gfx1101")).unwrap().0, "pyroclast-v1-linux-x86_64-gfx110x.tar.gz");
        assert_eq!(select_asset(&sums, p, ".tar.gz", Some("gfx1030")).unwrap().0, "pyroclast-v1-linux-x86_64-all.tar.gz");
        assert_eq!(select_asset(&sums, p, ".tar.gz", None).unwrap().0, "pyroclast-v1-linux-x86_64-all.tar.gz");
        assert!(select_asset(&[mk("other.tar.gz")], p, ".tar.gz", None).is_none());
        // runtime archives: target in the middle, or a single versioned archive
        let rs = vec![mk("pyroclast-hip-runtime-gfx110x-linux-x86_64.tar.gz"), mk("pyroclast-hip-runtime-all-linux-x86_64.tar.gz")];
        assert_eq!(select_runtime_asset(&rs, Some("gfx1100")).unwrap().0, "pyroclast-hip-runtime-gfx110x-linux-x86_64.tar.gz");
        assert_eq!(select_runtime_asset(&rs, Some("gfx1200")).unwrap().0, "pyroclast-hip-runtime-all-linux-x86_64.tar.gz");
        let one = vec![mk("pyroclast-hip-runtime-v1-linux-x86_64.tar.gz")];
        assert_eq!(select_runtime_asset(&one, None).unwrap().0, "pyroclast-hip-runtime-v1-linux-x86_64.tar.gz");
    }

    #[test] fn safe_archive_paths() {
        for ok in ["rocm/lib/libamdhip64.so.7", "./rocm/lib/x", "pyroclast", "dir/file name.so"] { assert!(safe_archive_path(ok), "{ok}"); }
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a\\b", "C:/x", "a//b"] { assert!(!safe_archive_path(bad), "{bad:?}"); }
    }

    #[test] fn download_refuses_bad_names_and_hashes() {
        let d = std::env::temp_dir().join(format!("pyroclast-runtime-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(download_checked("http://127.0.0.1:1/x", &d.join("../x.tar.gz"), &"a".repeat(64)).is_err());
        assert!(download_checked("http://127.0.0.1:1/x", &d.join("x.tar.gz"), "not-a-hash").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test] fn feed_defaults_to_github() {
        // pure formatting of release URLs; environment overrides are left to integration tests
        assert_eq!(release_feed("0.8.0"), format!("https://github.com/{}/releases/download/v0.8.0", DEFAULT_REPO));
        assert_eq!(release_feed("v0.8.0"), format!("https://github.com/{}/releases/download/v0.8.0", DEFAULT_REPO));
    }
}
