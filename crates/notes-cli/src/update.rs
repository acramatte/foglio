//! `notes update`: replace the running `notes` with the CLI from the latest
//! GitHub release. Nothing is installed unless the release's `SHA256SUMS`
//! carries a valid minisign signature from the release key embedded below,
//! the archive matches its signed checksum, and the extracted binary reports
//! the release version. Replacement is a same-directory rename, so a failure
//! at any step leaves the installed binary unchanged.

use notes_core::{Error, ErrorCode, Result};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/acramatte/foglio/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/acramatte/foglio/releases/latest";

/// Same key as `docs/foglio-release.pub` and the desktop update check.
const RELEASE_PUBLIC_KEY: &str = "RWTT27n1HSzADR0Sylcq5vOHoO1xUcbnU+VDibwyJpwXsMGmeFAGaWPL";

/// The CLI archive suffix for this build's own target, fixed at compile time
/// so an update never cross-grades to another platform's binary.
const PLATFORM: Option<&str> = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("linux-x86_64")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("darwin-aarch64")
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some("darwin-x86_64")
} else {
    None
};

/// Generous cap on any single download; the CLI archive is a few MB.
const MAX_DOWNLOAD: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct UpdateReport {
    pub current: String,
    pub latest: String,
    /// The executable this run replaced, if it replaced one.
    pub path: Option<PathBuf>,
}

/// Where releases come from and the key that signs them.
struct Source<'a> {
    latest_url: &'a str,
    public_key: &'a str,
    /// Refuse plain-HTTP URLs, including HTTPS-to-HTTP redirects.
    https_only: bool,
}

const GITHUB: Source<'static> = Source {
    latest_url: LATEST_RELEASE_URL,
    public_key: RELEASE_PUBLIC_KEY,
    https_only: true,
};

pub fn run(force: bool) -> Result<UpdateReport> {
    let exe = std::env::current_exe()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    run_with(&GITHUB, env!("CARGO_PKG_VERSION"), &exe, force)
}

fn run_with(source: &Source, current: &str, exe: &Path, force: bool) -> Result<UpdateReport> {
    let agent = ureq::AgentBuilder::new()
        .https_only(source.https_only)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("foglio-notes/", env!("CARGO_PKG_VERSION")))
        .build();
    let release: serde_json::Value = serde_json::from_slice(&download(&agent, source.latest_url)?)
        .map_err(|e| io_error(format!("reading the latest release metadata: {e}")))?;
    let latest = release_version(&release)?;
    let update_available = newer_version(&latest, current).unwrap_or(false);
    let mut report = UpdateReport {
        current: current.into(),
        latest: latest.clone(),
        path: None,
    };
    if !update_available && !force {
        return Ok(report);
    }

    let platform = PLATFORM.ok_or_else(|| {
        Error::new(
            ErrorCode::Unsupported,
            format!(
                "no prebuilt notes CLI for {}/{}; build from source",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        )
    })?;
    if package_managed(exe) {
        return Err(Error::new(
            ErrorCode::Unsupported,
            format!(
                "{} is managed by the Foglio system package; install the new Debian package from {RELEASES_PAGE} instead",
                exe.display()
            ),
        ));
    }
    let asset = format!("foglio-notes-v{latest}-{platform}.tar.gz");
    let sums = download(&agent, &asset_url(&release, "SHA256SUMS")?)?;
    let signature = download(&agent, &asset_url(&release, "SHA256SUMS.minisig")?)?;
    if !verify_signature(source.public_key, &sums, &signature) {
        return Err(io_error(
            "SHA256SUMS does not carry a valid release signature; nothing was installed",
        ));
    }
    let expected = checksum_for(&sums, &asset)
        .ok_or_else(|| io_error(format!("signed SHA256SUMS does not list {asset}")))?;
    let archive = download(&agent, &asset_url(&release, &asset)?)?;
    report.path = Some(install_verified(&archive, &expected, exe, &latest)?);
    Ok(report)
}

fn io_error(message: impl ToString) -> Error {
    Error::new(ErrorCode::Io, message)
}

fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let response = agent
        .get(url)
        .set(
            "Accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .call()
        .map_err(|e| io_error(format!("downloading {url}: {e}")))?;
    let mut body = Vec::new();
    response
        .into_reader()
        .take(MAX_DOWNLOAD)
        .read_to_end(&mut body)
        .map_err(|e| io_error(format!("downloading {url}: {e}")))?;
    Ok(body)
}

/// The version of a published, stable `vX.Y.Z` release.
fn release_version(release: &serde_json::Value) -> Result<String> {
    if release["draft"].as_bool() != Some(false) || release["prerelease"].as_bool() != Some(false) {
        return Err(io_error(
            "the latest release is not a published stable release",
        ));
    }
    release["tag_name"]
        .as_str()
        .and_then(|tag| tag.strip_prefix('v'))
        .filter(|version| newer_version(version, "0.0.0").is_some())
        .map(str::to_string)
        .ok_or_else(|| io_error("the latest release tag is not of the form vX.Y.Z"))
}

fn asset_url(release: &serde_json::Value, name: &str) -> Result<String> {
    release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|asset| asset["name"].as_str() == Some(name))
        .and_then(|asset| asset["browser_download_url"].as_str())
        .map(str::to_string)
        .ok_or_else(|| io_error(format!("the latest release has no {name} asset")))
}

/// Strict numeric x.y.z comparison; `None` when either side is not one.
fn newer_version(candidate: &str, current: &str) -> Option<bool> {
    fn parts(version: &str) -> Option<[u64; 3]> {
        let mut parts = version.split('.');
        let parsed = [
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ];
        parts.next().is_none().then_some(parsed)
    }
    Some(parts(candidate)? > parts(current)?)
}

fn verify_signature(public_key: &str, message: &[u8], signature: &[u8]) -> bool {
    use minisign_verify::{PublicKey, Signature};
    let Ok(public_key) = PublicKey::from_base64(public_key) else {
        return false;
    };
    let Some(signature) = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
    else {
        return false;
    };
    public_key.verify(message, &signature, false).is_ok()
}

/// The hex SHA-256 `SHA256SUMS` lists for exactly `name`.
fn checksum_for(sums: &[u8], name: &str) -> Option<String> {
    std::str::from_utf8(sums).ok()?.lines().find_map(|line| {
        let (digest, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| digest.to_ascii_lowercase())
    })
}

/// Binaries under /usr (but not /usr/local) come from the Debian package;
/// replacing them would desynchronise dpkg's view of the system.
fn package_managed(exe: &Path) -> bool {
    exe.starts_with("/usr") && !exe.starts_with("/usr/local")
}

/// The release home of an `install.sh` layout: `exe` is `<home>/<version>/notes`
/// and `<home>/current` is a symlink to that version's directory.
fn release_home(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    let home = dir.parent()?;
    let current = home.join("current");
    let linked = current.symlink_metadata().ok()?.file_type().is_symlink()
        && std::fs::canonicalize(&current).ok()? == std::fs::canonicalize(dir).ok()?;
    linked.then_some(home)
}

/// Check `archive` against `expected_sha256`, extract it, and confirm its
/// `notes` runs as `version`. Then, in an `install.sh` layout, install it as
/// `<home>/<version>` and repoint `<home>/current` at it; otherwise rename the
/// new `notes` over `exe`. Any failure before that switch leaves the installed
/// release as it was. Returns the new binary's path.
fn install_verified(
    archive: &[u8],
    expected_sha256: &str,
    exe: &Path,
    version: &str,
) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    if format!("{:x}", Sha256::digest(archive)) != expected_sha256 {
        return Err(io_error(
            "the downloaded archive does not match its signed checksum; nothing was installed",
        ));
    }
    let home = release_home(exe);
    let dir = home
        .or(exe.parent())
        .ok_or_else(|| io_error(format!("{} has no parent directory", exe.display())))?;
    // Staged in the directory it is installed to, so the renames stay on one filesystem.
    let staging = tempfile::Builder::new()
        .prefix(".notes-update-")
        .tempdir_in(dir)
        .map_err(|e| {
            Error::new(
                ErrorCode::Permission,
                format!("need write access to {} to update: {e}", dir.display()),
            )
        })?;
    let archive_path = staging.path().join("notes.tar.gz");
    std::fs::write(&archive_path, archive)?;
    let release = staging.path().join("release");
    std::fs::create_dir(&release)?;
    // -o: owned by whoever runs the update (even root), never the archive's build user.
    let status = Command::new("tar")
        .arg("-xozf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&release)
        .status()
        .map_err(|e| io_error(format!("running tar to extract the update: {e}")))?;
    let staged = release.join("notes");
    if !status.success() || !staged.is_file() {
        return Err(io_error(
            "the release archive does not contain a notes binary",
        ));
    }
    let expected = format!("notes {version}");
    let reported = run_version(&staged)
        .map_err(|e| io_error(format!("{}; nothing was installed", e.message)))?;
    if reported != expected {
        return Err(io_error(format!(
            "the downloaded binary reports {reported:?}, expected {expected:?}; nothing was installed"
        )));
    }
    let installed = match home {
        Some(home) => activate(home, &release, version, staging.path())?,
        None => {
            // Keep the installed binary's permissions rather than the archive's.
            if let Ok(metadata) = std::fs::metadata(exe) {
                std::fs::set_permissions(&staged, metadata.permissions())?;
            }
            std::fs::rename(&staged, exe).map_err(|e| {
                Error::new(
                    ErrorCode::Permission,
                    format!("could not replace {}: {e}", exe.display()),
                )
            })?;
            exe.to_path_buf()
        }
    };
    // Confirm what is now installed runs as the new version.
    let reported =
        run_version(&installed).map_err(|e| io_error(format!("{} after the update", e.message)))?;
    if reported != expected {
        return Err(io_error(format!(
            "{} reports {reported:?} after the update",
            installed.display()
        )));
    }
    Ok(installed)
}

/// Move `release` to `<home>/<version>`, repoint `<home>/current` at it, and
/// when that changed the active release, remove releases other than it and
/// the one `current` named before, which stays for rollback. `scratch` is a directory in `home` removed afterwards.
fn activate(home: &Path, release: &Path, version: &str, scratch: &Path) -> Result<PathBuf> {
    let current = home.join("current");
    // The release `current` names, however its link is spelled (9.9.7/, ./9.9.7
    // or an absolute path), so the rollback copy is recognised.
    let home_real = std::fs::canonicalize(home).ok();
    let previous = std::fs::canonicalize(&current)
        .ok()
        .filter(|p| p.parent().is_some() && p.parent() == home_real.as_deref())
        .and_then(|p| p.file_name().map(ToOwned::to_owned));
    let target = home.join(version);
    // A reinstall of the same version steps the old copy aside, and puts it
    // back if the new one cannot take its place.
    let replaced = scratch.join("replaced");
    let stepped_aside = target.symlink_metadata().is_ok();
    if stepped_aside {
        std::fs::rename(&target, &replaced)?;
    }
    if let Err(e) = std::fs::rename(release, &target) {
        if stepped_aside {
            let _ = std::fs::rename(&replaced, &target);
        }
        return Err(Error::new(
            ErrorCode::Permission,
            format!("could not install {}: {e}", target.display()),
        ));
    }
    // rename(2) replaces the link itself, so `current` always resolves.
    let link = scratch.join("current");
    std::os::unix::fs::symlink(version, &link)
        .and_then(|()| std::fs::rename(&link, &current))
        .map_err(|e| {
            Error::new(
                ErrorCode::Permission,
                format!(
                    "could not point {} at {version}; the active release is unchanged: {e}",
                    current.display()
                ),
            )
        })?;
    // Prune only when the active release changed: a reinstall keeps the rollback
    // copy. Best effort: the update itself is done.
    if previous.as_deref() == Some(std::ffi::OsStr::new(version)) {
        return Ok(target.join("notes"));
    }
    for entry in std::fs::read_dir(home).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let keep = name == "current"
            || name == version
            || previous.as_deref() == Some(name.as_os_str())
            || !name.to_str().is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            });
        if !keep && entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(target.join("notes"))
}

/// `<path> --version`, retrying briefly on ETXTBSY: a just-written executable
/// can be "busy" while a concurrently forked child still holds its fd.
fn run_version(path: &Path) -> Result<String> {
    let mut attempts = 0;
    loop {
        match Command::new(path).arg("--version").output() {
            Ok(out) if out.status.success() => {
                return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
            }
            Ok(_) => {
                return Err(io_error(format!(
                    "{} --version failed (corrupt download or wrong platform)",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(io_error(format!("running {}: {e}", path.display()))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // Test-only key pair shared with the desktop update tests; the signature
    // covers the bytes "v0.3.0\n".
    const TEST_PUBLIC_KEY: &str = "RWT7HHo9QQLZaqz3YPuwDsCbx9FEDbX62A4EbY3axnm2y8LwGgeFmzWp";
    const TEST_SIGNATURE: &str = "untrusted comment: \nRUT7HHo9QQLZajXArKJJytC3k4glFY9F5prRPMoa+0FF+VPQop8R3bIreLG4b+/d4d6uHLlqn0VmlOT7vzLMMY8whtGiNGBI9gY=\ntrusted comment: timestamp:1789461107\nd7jfKt24LHagThPUwTdJ1GLtsBLFBtRnmaUT1LxNcxWRz9GunFEQiG/Jj3fWRKaAq/MgNRT+OSbe1VGbDu8xAQ==\n";

    #[test]
    fn signature_must_match_key_and_message() {
        let sig = TEST_SIGNATURE.as_bytes();
        assert!(verify_signature(TEST_PUBLIC_KEY, b"v0.3.0\n", sig));
        assert!(!verify_signature(TEST_PUBLIC_KEY, b"v0.4.0\n", sig));
        assert!(!verify_signature(RELEASE_PUBLIC_KEY, b"v0.3.0\n", sig));
        assert!(!verify_signature(
            TEST_PUBLIC_KEY,
            b"v0.3.0\n",
            b"not a signature"
        ));
    }

    #[test]
    fn checksum_lookup_matches_the_exact_asset_name() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!(
            "{a}  foglio-notes-v1.0.0-linux-x86_64.tar.gz.old\n{b}  foglio-notes-v1.0.0-linux-x86_64.tar.gz\nshort  x.tar.gz\n"
        );
        assert_eq!(
            checksum_for(sums.as_bytes(), "foglio-notes-v1.0.0-linux-x86_64.tar.gz"),
            Some("b".repeat(64))
        );
        assert_eq!(
            checksum_for(sums.as_bytes(), "foglio-notes-v0.9.0-linux-x86_64.tar.gz"),
            None
        );
        assert_eq!(checksum_for(sums.as_bytes(), "x.tar.gz"), None);
    }

    #[test]
    fn only_stable_vxyz_releases_are_accepted() {
        let release = |tag: &str, draft: bool, prerelease: bool| serde_json::json!({"tag_name": tag, "draft": draft, "prerelease": prerelease});
        assert_eq!(
            release_version(&release("v1.2.3", false, false)).unwrap(),
            "1.2.3"
        );
        assert!(release_version(&release("v1.2.3", true, false)).is_err());
        assert!(release_version(&release("v1.2.3", false, true)).is_err());
        assert!(release_version(&release("1.2.3", false, false)).is_err());
        assert!(release_version(&release("v1.2.3-rc1", false, false)).is_err());
        assert!(release_version(&serde_json::json!({})).is_err());
        assert_eq!(newer_version("0.10.0", "0.9.9"), Some(true));
        assert_eq!(newer_version("0.6.1", "0.6.1"), Some(false));
        assert_eq!(newer_version("0.6.1.1", "0.6.1"), None);
    }

    #[test]
    fn debian_installs_are_left_to_the_package() {
        assert!(package_managed(Path::new("/usr/bin/notes")));
        assert!(!package_managed(Path::new("/usr/local/bin/notes")));
        assert!(!package_managed(Path::new("/home/me/.local/bin/notes")));
    }

    /// A release-shaped archive whose `notes` prints `notes <version>`.
    fn archive(dir: &Path, version: &str) -> Vec<u8> {
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        let script = src.join("notes");
        fs::write(&script, format!("#!/bin/sh\necho 'notes {version}'\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let out = dir.join("a.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&out)
                .arg("-C")
                .arg(&src)
                .arg("notes")
                .status()
                .unwrap()
                .success()
        );
        fs::read(out).unwrap()
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    fn installed(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("bin/notes");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "old binary").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        exe
    }

    fn staging_left(exe: &Path) -> bool {
        fs::read_dir(exe.parent().unwrap()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".notes-update-")
        })
    }

    #[test]
    fn verified_archive_replaces_the_binary_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.9");
        let exe = installed(dir.path());
        assert_eq!(
            install_verified(&archive, &sha(&archive), &exe, "9.9.9").unwrap(),
            exe
        );
        assert_eq!(run_version(&exe).unwrap(), "notes 9.9.9");
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!staging_left(&exe));
    }

    #[test]
    fn install_sh_layout_gets_a_new_version_dir_and_current_is_repointed() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.9");
        let home = dir.path().join("opt/foglio");
        for version in ["0.0.1", "0.0.2"] {
            fs::create_dir_all(home.join(version)).unwrap();
            fs::write(home.join(version).join("notes"), version).unwrap();
        }
        fs::create_dir(home.join("notes-data")).unwrap();
        std::os::unix::fs::symlink("0.0.2", home.join("current")).unwrap();
        let exe = home.join("0.0.2/notes");

        let installed = install_verified(&archive, &sha(&archive), &exe, "9.9.9").unwrap();
        assert_eq!(installed, home.join("9.9.9/notes"));
        assert_eq!(
            fs::read_link(home.join("current")).unwrap(),
            Path::new("9.9.9")
        );
        assert_eq!(
            run_version(&home.join("current/notes")).unwrap(),
            "notes 9.9.9"
        );
        // The release it replaced stays for rollback; older ones go; other names stay.
        let mut left: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["0.0.2", "9.9.9", "current", "notes-data"]);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "0.0.2");

        // A reinstall of the active version replaces it in place.
        let exe = home.join("9.9.9/notes");
        install_verified(&archive, &sha(&archive), &exe, "9.9.9").unwrap();
        assert_eq!(
            fs::read_link(home.join("current")).unwrap(),
            Path::new("9.9.9")
        );
        assert!(home.join("0.0.2").is_dir());
        assert!(!staging_left(&home.join("x")));
    }

    #[test]
    fn checksum_or_version_mismatch_leaves_the_binary_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.8");
        let exe = installed(dir.path());
        let wrong = "0".repeat(64);
        assert!(install_verified(&archive, &wrong, &exe, "9.9.8").is_err());
        assert!(install_verified(&archive, &sha(&archive), &exe, "9.9.9").is_err());
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old binary");
        assert!(!staging_left(&exe));
    }

    /// An `install.sh` layout under `dir` with `releases` installed and
    /// `current` spelled as `link`. Returns the release home.
    fn layout(dir: &Path, releases: &[&str], link: &str) -> PathBuf {
        let home = dir.join("opt/foglio");
        for version in releases {
            fs::create_dir_all(home.join(version)).unwrap();
            fs::write(home.join(version).join("notes"), version).unwrap();
        }
        std::os::unix::fs::symlink(link, home.join("current")).unwrap();
        home
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rollback_links_spelled_other_ways_keep_their_release() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.9");
        let absolute = dir.path().join("opt/foglio/0.0.2");
        for link in ["0.0.2/", "./0.0.2", absolute.to_str().unwrap()] {
            let home = dir.path().join("opt/foglio");
            let _ = fs::remove_dir_all(&home);
            let home_made = layout(dir.path(), &["0.0.1", "0.0.2"], link);
            assert_eq!(home_made, home);
            let exe = home.join("0.0.2/notes");
            install_verified(&archive, &sha(&archive), &exe, "9.9.9").unwrap();
            assert_eq!(entries(&home), ["0.0.2", "9.9.9", "current"], "{link}");
        }
    }

    #[test]
    fn a_dangling_link_at_the_version_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.9");
        let home = layout(dir.path(), &["0.0.2"], "0.0.2");
        std::os::unix::fs::symlink("missing", home.join("9.9.9")).unwrap();
        let installed =
            install_verified(&archive, &sha(&archive), &home.join("0.0.2/notes"), "9.9.9").unwrap();
        assert_eq!(run_version(&installed).unwrap(), "notes 9.9.9");
    }

    // Signed with a throwaway key whose secret half was discarded. To change the
    // fixtures, generate a new pair with `minisign -G -W`, re-sign SHA256SUMS,
    // and replace this key.
    const FIXTURE_KEY: &str = "RWSNqBxllmCmMV1pJhpRFa42Iw2uU2d4YYGTQQ3lh9SE/JE4clhk2f6e";
    const FIXTURE_ARCHIVE: &[u8] = include_bytes!("../tests/fixtures/update/notes-9.9.9.tar.gz");
    const FIXTURE_SUMS: &[u8] = include_bytes!("../tests/fixtures/update/SHA256SUMS");
    const FIXTURE_SIG: &[u8] = include_bytes!("../tests/fixtures/update/SHA256SUMS.minisig");

    /// Serve a v9.9.9 release over local HTTP: the metadata at /latest, and the
    /// assets `edit` leaves (by name) under /download/. Returns /latest's URL.
    type Assets = Vec<(String, Vec<u8>)>;

    fn serve(edit: impl FnOnce(&mut Assets)) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut assets = vec![
            ("SHA256SUMS".to_string(), FIXTURE_SUMS.to_vec()),
            ("SHA256SUMS.minisig".to_string(), FIXTURE_SIG.to_vec()),
        ];
        if let Some(platform) = PLATFORM {
            let name = format!("foglio-notes-v9.9.9-{platform}.tar.gz");
            assets.push((name, FIXTURE_ARCHIVE.to_vec()));
        }
        edit(&mut assets);
        let listed: Vec<_> = assets
            .iter()
            .map(|(name, _)| {
                serde_json::json!({"name": name, "browser_download_url": format!("{base}/download/{name}")})
            })
            .collect();
        let metadata = serde_json::json!({
            "tag_name": "v9.9.9", "draft": false, "prerelease": false, "assets": listed,
        });
        let mut files: Vec<_> = assets
            .into_iter()
            .map(|(name, body)| (format!("/download/{name}"), body))
            .collect();
        files.push(("/latest".into(), metadata.to_string().into_bytes()));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                let _ = reader.read_line(&mut request);
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 2 {
                    header.clear();
                }
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let (status, body) = files
                    .iter()
                    .find(|(p, _)| p == path)
                    .map_or(("404 Not Found", &[][..]), |(_, b)| ("200 OK", &b[..]));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(body);
            }
        });
        format!("{base}/latest")
    }

    fn update(url: &str, https_only: bool, current: &str, exe: &Path) -> Result<UpdateReport> {
        let source = Source {
            latest_url: url,
            public_key: FIXTURE_KEY,
            https_only,
        };
        run_with(&source, current, exe, false)
    }

    #[test]
    fn signed_release_is_downloaded_and_installed_beside_the_current_one() {
        if PLATFORM.is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = layout(dir.path(), &["0.0.1", "0.0.2"], "0.0.2");
        let url = serve(|_| {});
        let report = update(&url, false, "0.0.2", &home.join("0.0.2/notes")).unwrap();
        assert_eq!(
            (report.current.as_str(), report.latest.as_str()),
            ("0.0.2", "9.9.9")
        );
        assert_eq!(report.path, Some(home.join("9.9.9/notes")));
        assert_eq!(
            run_version(&home.join("current/notes")).unwrap(),
            "notes 9.9.9"
        );
        assert_eq!(entries(&home), ["0.0.2", "9.9.9", "current"]);
    }

    #[test]
    fn an_up_to_date_install_downloads_nothing_more() {
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        // No assets: any attempt to fetch one would fail the update.
        let url = serve(|assets| assets.clear());
        let report = update(&url, false, "9.9.9", &exe).unwrap();
        assert_eq!(report.path, None);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old binary");
    }

    #[test]
    fn unverifiable_releases_are_refused_before_anything_changes() {
        if PLATFORM.is_none() {
            return;
        }
        let refusals = [
            "valid release signature",
            "no SHA256SUMS.minisig asset",
            "does not match its signed checksum",
        ];
        for (case, message) in refusals.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let home = layout(dir.path(), &["0.0.2"], "0.0.2");
            let url = serve(|assets| match case {
                0 => assets[0].1[0] ^= 1,
                1 => drop(assets.remove(1)),
                _ => assets[2].1.push(0),
            });
            let error = update(&url, false, "0.0.2", &home.join("0.0.2/notes")).unwrap_err();
            assert!(error.message.contains(message), "{}", error.message);
            assert_eq!(entries(&home), ["0.0.2", "current"]);
            assert_eq!(
                fs::read_link(home.join("current")).unwrap(),
                Path::new("0.0.2")
            );
        }
    }

    #[test]
    fn plain_http_is_refused_when_https_is_required() {
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let url = serve(|_| {});
        assert!(update(&url, true, "0.0.2", &exe).is_err());
        assert!(update(&url, false, "9.9.9", &exe).is_ok());
    }
}
