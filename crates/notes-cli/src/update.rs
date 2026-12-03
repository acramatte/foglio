//! `notes update`: replace the running `notes` with the CLI from the latest
//! GitHub release after verifying the release's minisign signature over
//! `SHA256SUMS`, the archive's SHA-256 digest, and the extracted binary's
//! `--version` output.

use minisign_verify::{PublicKey, Signature};
use notes_core::{Error, ErrorCode, Result};
use std::{
    ffi::{OsStr, OsString},
    fmt,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
    time::Duration,
};

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/acramatte/foglio/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/acramatte/foglio/releases/latest";
const RELEASE_PUBLIC_KEY_FILE: &str = include_str!("../../../docs/foglio-release.pub");

const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u64; 3]);

impl FromStr for Version {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let parse_part = |part: &str| -> Option<u64> {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let mut parts = value.split('.');
        let parsed = (|| {
            let v = [
                parse_part(parts.next()?)?,
                parse_part(parts.next()?)?,
                parse_part(parts.next()?)?,
            ];
            parts.next().is_none().then_some(Self(v))
        })();
        parsed.ok_or_else(|| io_error(format!("invalid X.Y.Z release version: {value:?}")))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0[0], self.0[1], self.0[2])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    LinuxX86_64,
    DarwinAarch64,
    DarwinX86_64,
}

impl Platform {
    const fn current() -> Option<Self> {
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxX86_64)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::DarwinAarch64)
        } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Some(Self::DarwinX86_64)
        } else {
            None
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::DarwinAarch64 => "darwin-aarch64",
            Self::DarwinX86_64 => "darwin-x86_64",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InstallTarget {
    Versioned { home: PathBuf, active_dir: OsString },
    Standalone { exe: PathBuf, parent: PathBuf },
}

impl InstallTarget {
    fn detect(exe: &Path) -> Result<Self> {
        if exe.starts_with("/usr") && !exe.starts_with("/usr/local") {
            return Err(Error::new(
                ErrorCode::Unsupported,
                format!(
                    "{} is managed by the Foglio system package; install the new Debian package from {RELEASES_PAGE} instead",
                    exe.display()
                ),
            ));
        }
        let parent = exe
            .parent()
            .ok_or_else(|| io_error(format!("{} has no parent directory", exe.display())))?;
        if let (Some(active_dir), Some(home)) = (parent.file_name(), parent.parent()) {
            let current = home.join("current");
            let is_active_release = current
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
                && match (
                    std::fs::canonicalize(&current),
                    std::fs::canonicalize(parent),
                ) {
                    (Ok(linked), Ok(actual)) => linked == actual,
                    _ => false,
                };
            if is_active_release {
                return Ok(Self::Versioned {
                    home: home.to_path_buf(),
                    active_dir: active_dir.to_os_string(),
                });
            }
        }
        Ok(Self::Standalone {
            exe: exe.to_path_buf(),
            parent: parent.to_path_buf(),
        })
    }

    fn staging_parent(&self) -> &Path {
        match self {
            Self::Versioned { home, .. } => home,
            Self::Standalone { parent, .. } => parent,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            *slot = ((hi << 4) | lo) as u8;
        }
        Some(Self(out))
    }

    fn of(bytes: &[u8]) -> Self {
        use sha2::{Digest, Sha256};
        Self(Sha256::digest(bytes).into())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    UpToDate {
        current: Version,
        latest: Version,
    },
    Updated {
        current: Version,
        latest: Version,
        path: PathBuf,
    },
}

struct Source<'a> {
    latest_url: &'a str,
    public_key: PublicKey,
    #[cfg(test)]
    allow_http: bool,
}

fn github_source() -> Source<'static> {
    Source {
        latest_url: LATEST_RELEASE_URL,
        public_key: PublicKey::decode(RELEASE_PUBLIC_KEY_FILE)
            .expect("docs/foglio-release.pub must contain a valid minisign public key"),
        #[cfg(test)]
        allow_http: false,
    }
}

pub fn run(force: bool) -> Result<UpdateOutcome> {
    let platform = Platform::current().ok_or_else(|| {
        Error::new(
            ErrorCode::Unsupported,
            format!(
                "no prebuilt notes CLI for {}/{}; build from source",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        )
    })?;
    let exe = std::env::current_exe()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let target = InstallTarget::detect(&exe)?;
    let current: Version = env!("CARGO_PKG_VERSION").parse()?;
    run_with(&github_source(), platform, current, &target, force)
}

fn run_with(
    source: &Source,
    platform: Platform,
    current: Version,
    target: &InstallTarget,
    force: bool,
) -> Result<UpdateOutcome> {
    #[cfg(not(test))]
    let https_only = true;
    #[cfg(test)]
    let https_only = !source.allow_http;

    let agent = ureq::AgentBuilder::new()
        .https_only(https_only)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("foglio-notes/", env!("CARGO_PKG_VERSION")))
        .build();
    let metadata = download(&agent, source.latest_url, MAX_METADATA_BYTES)?;
    let release: serde_json::Value = serde_json::from_slice(&metadata)
        .map_err(|e| io_error(format!("reading the latest release metadata: {e}")))?;
    let latest = release_version(&release)?;
    if latest <= current && !force {
        return Ok(UpdateOutcome::UpToDate { current, latest });
    }

    let asset = format!("foglio-notes-v{latest}-{}.tar.gz", platform.as_str());
    let sums = download(
        &agent,
        &asset_url(&release, "SHA256SUMS")?,
        MAX_METADATA_BYTES,
    )?;
    let signature = download(
        &agent,
        &asset_url(&release, "SHA256SUMS.minisig")?,
        MAX_METADATA_BYTES,
    )?;
    if !verify_signature(&source.public_key, &sums, &signature) {
        return Err(io_error(
            "SHA256SUMS does not carry a valid release signature; nothing was installed",
        ));
    }
    let expected = checksum_for(&sums, &asset)
        .ok_or_else(|| io_error(format!("signed SHA256SUMS does not list {asset}")))?;
    let archive = download(&agent, &asset_url(&release, &asset)?, MAX_ARCHIVE_BYTES)?;
    let path = install_verified(&archive, expected, target, latest)?;
    Ok(UpdateOutcome::Updated {
        current,
        latest,
        path,
    })
}

fn io_error(message: impl ToString) -> Error {
    Error::new(ErrorCode::Io, message)
}

fn download(agent: &ureq::Agent, url: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let response = agent
        .get(url)
        .set(
            "Accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .call()
        .map_err(|e| io_error(format!("downloading {url}: {e}")))?;
    read_bounded(response.into_reader(), max_bytes)
        .map_err(|e| io_error(format!("downloading {url}: {e}")))
}

fn read_bounded(reader: impl Read, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    reader.take(max_bytes + 1).read_to_end(&mut body)?;
    if body.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("response exceeds {max_bytes}-byte limit"),
        ));
    }
    Ok(body)
}

fn release_version(release: &serde_json::Value) -> Result<Version> {
    if release["draft"].as_bool() != Some(false) || release["prerelease"].as_bool() != Some(false) {
        return Err(io_error(
            "the latest release is not a published stable release",
        ));
    }
    release["tag_name"]
        .as_str()
        .and_then(|tag| tag.strip_prefix('v'))
        .ok_or_else(|| io_error("the latest release tag is not of the form vX.Y.Z"))
        .and_then(|version| {
            version
                .parse()
                .map_err(|_| io_error("the latest release tag is not of the form vX.Y.Z"))
        })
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

fn verify_signature(public_key: &PublicKey, message: &[u8], signature: &[u8]) -> bool {
    let Some(signature) = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
    else {
        return false;
    };
    public_key.verify(message, &signature, false).is_ok()
}

fn checksum_for(sums: &[u8], name: &str) -> Option<Sha256Digest> {
    let mut matches = std::str::from_utf8(sums).ok()?.lines().filter_map(|line| {
        let (digest, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name).then(|| Sha256Digest::from_hex(digest))
    });
    let first = matches.next()??;
    matches.all(|m| m == Some(first)).then_some(first)
}

fn install_verified(
    archive: &[u8],
    expected: Sha256Digest,
    target: &InstallTarget,
    version: Version,
) -> Result<PathBuf> {
    if Sha256Digest::of(archive) != expected {
        return Err(io_error(
            "the downloaded archive does not match its signed checksum; nothing was installed",
        ));
    }
    let dir = target.staging_parent();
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
    let expected_version = format!("notes {version}");
    let reported = run_version(&staged)
        .map_err(|e| io_error(format!("{}; nothing was installed", e.message)))?;
    if reported != expected_version {
        return Err(io_error(format!(
            "the downloaded binary reports {reported:?}, expected {expected_version:?}; nothing was installed"
        )));
    }
    let (installed, runnable) = match target {
        InstallTarget::Versioned { home, active_dir } => {
            let path = activate(home, active_dir, &release, version, staging.path())?;
            (path, home.join("current/notes"))
        }
        InstallTarget::Standalone { exe, .. } => {
            if let Ok(metadata) = std::fs::metadata(exe) {
                std::fs::set_permissions(&staged, metadata.permissions())?;
            }
            std::fs::rename(&staged, exe).map_err(|e| {
                Error::new(
                    ErrorCode::Permission,
                    format!("could not replace {}: {e}", exe.display()),
                )
            })?;
            (exe.clone(), exe.clone())
        }
    };
    let reported =
        run_version(&runnable).map_err(|e| io_error(format!("{} after the update", e.message)))?;
    if reported != expected_version {
        return Err(io_error(format!(
            "{} reports {reported:?} after the update",
            runnable.display()
        )));
    }
    Ok(installed)
}

fn activate(
    home: &Path,
    active_dir: &OsStr,
    release: &Path,
    version: Version,
    scratch: &Path,
) -> Result<PathBuf> {
    let version_str = version.to_string();
    let current = home.join("current");
    let target = home.join(&version_str);
    let link = scratch.join("current");
    std::os::unix::fs::symlink(&version_str, &link).map_err(|e| {
        Error::new(
            ErrorCode::Permission,
            format!("could not stage symlink for {version}: {e}"),
        )
    })?;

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
    if let Err(e) = std::fs::rename(&link, &current) {
        let _ = std::fs::remove_dir_all(&target);
        if stepped_aside {
            let _ = std::fs::rename(&replaced, &target);
        }
        return Err(Error::new(
            ErrorCode::Permission,
            format!(
                "could not point {} at {version}; the active release is unchanged: {e}",
                current.display()
            ),
        ));
    }

    if active_dir == OsStr::new(&version_str) {
        return Ok(target.join("notes"));
    }
    for entry in std::fs::read_dir(home).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let is_release_dir = name.to_str().is_some_and(|n| n.parse::<Version>().is_ok());
        let keep = name == "current"
            || name == OsStr::new(&version_str)
            || name == active_dir
            || !is_release_dir;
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

    const FIXTURE_KEY: &str = "RWSNqBxllmCmMV1pJhpRFa42Iw2uU2d4YYGTQQ3lh9SE/JE4clhk2f6e";
    const FIXTURE_ARCHIVE: &[u8] = include_bytes!("../tests/fixtures/update/notes-9.9.9.tar.gz");
    const FIXTURE_SUMS: &[u8] = include_bytes!("../tests/fixtures/update/SHA256SUMS");
    const FIXTURE_SIG: &[u8] = include_bytes!("../tests/fixtures/update/SHA256SUMS.minisig");

    fn v(s: &str) -> Version {
        s.parse().unwrap()
    }

    fn fixture_key() -> PublicKey {
        PublicKey::from_base64(FIXTURE_KEY).unwrap()
    }

    #[test]
    fn embedded_release_public_key_decodes() {
        let source = github_source();
        assert!(!source.allow_http);
    }

    #[test]
    fn signature_must_match_key_and_message() {
        let key = fixture_key();
        let release_key = github_source().public_key;
        assert!(verify_signature(&key, FIXTURE_SUMS, FIXTURE_SIG));
        let mut tampered = FIXTURE_SUMS.to_vec();
        tampered[0] ^= 1;
        assert!(!verify_signature(&key, &tampered, FIXTURE_SIG));
        assert!(!verify_signature(&release_key, FIXTURE_SUMS, FIXTURE_SIG));
        assert!(!verify_signature(&key, FIXTURE_SUMS, b"not a signature"));
    }

    #[test]
    fn checksum_lookup_matches_exact_name_and_rejects_conflicting_duplicates() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!(
            "{a}  foglio-notes-v1.0.0-linux-x86_64.tar.gz.old\n{b} *foglio-notes-v1.0.0-linux-x86_64.tar.gz\nshort  x.tar.gz\n"
        );
        assert_eq!(
            checksum_for(sums.as_bytes(), "foglio-notes-v1.0.0-linux-x86_64.tar.gz"),
            Sha256Digest::from_hex(&"b".repeat(64))
        );
        assert_eq!(
            checksum_for(sums.as_bytes(), "foglio-notes-v0.9.0-linux-x86_64.tar.gz"),
            None
        );
        assert_eq!(checksum_for(sums.as_bytes(), "x.tar.gz"), None);

        let conflicting = format!(
            "{a}  foglio-notes-v1.0.0-linux-x86_64.tar.gz\n{b}  foglio-notes-v1.0.0-linux-x86_64.tar.gz\n"
        );
        assert_eq!(
            checksum_for(
                conflicting.as_bytes(),
                "foglio-notes-v1.0.0-linux-x86_64.tar.gz"
            ),
            None
        );
        let malformed_dup = format!(
            "short  foglio-notes-v1.0.0-linux-x86_64.tar.gz\n{b}  foglio-notes-v1.0.0-linux-x86_64.tar.gz\n"
        );
        assert_eq!(
            checksum_for(
                malformed_dup.as_bytes(),
                "foglio-notes-v1.0.0-linux-x86_64.tar.gz"
            ),
            None
        );
    }

    #[test]
    fn read_bounded_rejects_responses_over_the_limit_without_truncating() {
        assert_eq!(read_bounded(&b"abcd"[..], 4).unwrap(), b"abcd");
        let err = read_bounded(&b"abcde"[..], 4).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn only_stable_vxyz_releases_are_accepted() {
        let release = |tag: &str, draft: bool, prerelease: bool| serde_json::json!({"tag_name": tag, "draft": draft, "prerelease": prerelease});
        assert_eq!(
            release_version(&release("v1.2.3", false, false)).unwrap(),
            v("1.2.3")
        );
        assert!(release_version(&release("v1.2.3", true, false)).is_err());
        assert!(release_version(&release("v1.2.3", false, true)).is_err());
        assert!(release_version(&release("1.2.3", false, false)).is_err());
        assert!(release_version(&release("v1.2.3-rc1", false, false)).is_err());
        assert!(release_version(&serde_json::json!({})).is_err());
        assert!(v("0.10.0") > v("0.9.9"));
        assert_eq!(v("0.6.1"), v("0.6.1"));
        for bad in ["0.6.1.1", "0.6", "+1.2.3", "1..2", "...", ""] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
    }

    #[test]
    fn debian_installs_are_rejected_at_target_detection() {
        let err = InstallTarget::detect(Path::new("/usr/bin/notes")).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert!(InstallTarget::detect(Path::new("/usr/local/bin/notes")).is_ok());
        assert!(InstallTarget::detect(Path::new("/home/me/.local/bin/notes")).is_ok());
    }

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

    fn installed(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.join("bin/notes");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "old binary").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        exe
    }

    fn staging_left(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().any(|e| {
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
        let target = InstallTarget::detect(&exe).unwrap();
        assert_eq!(
            install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).unwrap(),
            exe
        );
        assert_eq!(run_version(&exe).unwrap(), "notes 9.9.9");
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!staging_left(exe.parent().unwrap()));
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
        fs::create_dir(home.join("2026")).unwrap();
        fs::create_dir(home.join("...")).unwrap();
        std::os::unix::fs::symlink("0.0.2", home.join("current")).unwrap();
        let exe = home.join("0.0.2/notes");

        let target = InstallTarget::detect(&exe).unwrap();
        let installed =
            install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).unwrap();
        assert_eq!(installed, home.join("9.9.9/notes"));
        assert_eq!(
            fs::read_link(home.join("current")).unwrap(),
            Path::new("9.9.9")
        );
        assert_eq!(
            run_version(&home.join("current/notes")).unwrap(),
            "notes 9.9.9"
        );
        assert_eq!(
            entries(&home),
            ["...", "0.0.2", "2026", "9.9.9", "current", "notes-data"]
        );
        assert_eq!(fs::read_to_string(&exe).unwrap(), "0.0.2");

        let exe = home.join("9.9.9/notes");
        let target = InstallTarget::detect(&exe).unwrap();
        install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).unwrap();
        assert_eq!(
            fs::read_link(home.join("current")).unwrap(),
            Path::new("9.9.9")
        );
        assert!(home.join("0.0.2").is_dir());
        assert!(!staging_left(&home));
    }

    #[test]
    fn failed_current_repoint_on_reinstall_restores_the_active_release() {
        let dir = tempfile::tempdir().unwrap();
        let home = layout(dir.path(), &["0.0.2"], "0.0.2");
        fs::remove_file(home.join("current")).unwrap();
        fs::create_dir(home.join("current")).unwrap();
        fs::write(home.join("current/keep"), "x").unwrap();

        let scratch = tempfile::tempdir_in(&home).unwrap();
        let staged = scratch.path().join("release");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("notes"), "new").unwrap();

        let err = activate(
            &home,
            OsStr::new("0.0.2"),
            &staged,
            v("0.0.2"),
            scratch.path(),
        )
        .unwrap_err();
        assert!(err.message.contains("unchanged"), "{}", err.message);
        assert_eq!(
            fs::read_to_string(home.join("0.0.2/notes")).unwrap(),
            "0.0.2"
        );
    }

    #[test]
    fn checksum_or_version_mismatch_leaves_the_binary_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.8");
        let exe = installed(dir.path());
        let target = InstallTarget::detect(&exe).unwrap();
        let wrong = Sha256Digest([0; 32]);
        assert!(install_verified(&archive, wrong, &target, v("9.9.8")).is_err());
        assert!(
            install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).is_err()
        );
        assert_eq!(fs::read_to_string(&exe).unwrap(), "old binary");
        assert!(!staging_left(exe.parent().unwrap()));
    }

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
            let target = InstallTarget::detect(&exe).unwrap();
            install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).unwrap();
            assert_eq!(entries(&home), ["0.0.2", "9.9.9", "current"], "{link}");
        }
    }

    #[test]
    fn a_dangling_link_at_the_version_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path(), "9.9.9");
        let home = layout(dir.path(), &["0.0.2"], "0.0.2");
        std::os::unix::fs::symlink("missing", home.join("9.9.9")).unwrap();
        let target = InstallTarget::detect(&home.join("0.0.2/notes")).unwrap();
        let installed =
            install_verified(&archive, Sha256Digest::of(&archive), &target, v("9.9.9")).unwrap();
        assert_eq!(run_version(&installed).unwrap(), "notes 9.9.9");
    }

    type Assets = Vec<(String, Vec<u8>)>;

    fn serve_with_extra(
        platform: Platform,
        extra_routes: Vec<(String, Vec<u8>)>,
        edit: impl FnOnce(&mut Assets),
    ) -> (String, String) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut assets = vec![
            ("SHA256SUMS".to_string(), FIXTURE_SUMS.to_vec()),
            ("SHA256SUMS.minisig".to_string(), FIXTURE_SIG.to_vec()),
            (
                format!("foglio-notes-v9.9.9-{}.tar.gz", platform.as_str()),
                FIXTURE_ARCHIVE.to_vec(),
            ),
        ];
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
        files.extend(extra_routes);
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
        (base.clone(), format!("{base}/latest"))
    }

    fn serve(edit: impl FnOnce(&mut Assets)) -> String {
        serve_with_extra(Platform::LinuxX86_64, Vec::new(), edit).1
    }

    fn update(url: &str, current: &str, exe: &Path) -> Result<UpdateOutcome> {
        let source = Source {
            latest_url: url,
            public_key: fixture_key(),
            allow_http: true,
        };
        let target = InstallTarget::detect(exe)?;
        run_with(&source, Platform::LinuxX86_64, v(current), &target, false)
    }

    #[test]
    fn signed_release_is_downloaded_and_installed_beside_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = layout(dir.path(), &["0.0.1", "0.0.2"], "0.0.2");
        let url = serve(|_| {});
        let outcome = update(&url, "0.0.2", &home.join("0.0.2/notes")).unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                current: v("0.0.2"),
                latest: v("9.9.9"),
                path: home.join("9.9.9/notes"),
            }
        );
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
        let url = serve(|assets| assets.clear());
        for current in ["9.9.9", "9.9.10"] {
            let outcome = update(&url, current, &exe).unwrap();
            assert_eq!(
                outcome,
                UpdateOutcome::UpToDate {
                    current: v(current),
                    latest: v("9.9.9"),
                }
            );
            assert_eq!(fs::read_to_string(&exe).unwrap(), "old binary");
        }
    }

    #[test]
    fn unverifiable_releases_are_refused_before_anything_changes() {
        let refusals = [
            "valid release signature",
            "no SHA256SUMS.minisig asset",
            "does not match its signed checksum",
            "exceeds",
        ];
        for (case, message) in refusals.into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let home = layout(dir.path(), &["0.0.2"], "0.0.2");
            let url = serve(|assets| match case {
                0 => assets[0].1[0] ^= 1,
                1 => drop(assets.remove(1)),
                2 => assets[2].1.push(0),
                _ => assets[0].1 = vec![b' '; (MAX_METADATA_BYTES + 1) as usize],
            });
            let error = update(&url, "0.0.2", &home.join("0.0.2/notes")).unwrap_err();
            assert!(error.message.contains(message), "{}", error.message);
            assert_eq!(entries(&home), ["0.0.2", "current"]);
            assert_eq!(
                fs::read_link(home.join("current")).unwrap(),
                Path::new("0.0.2")
            );
        }
    }

    #[test]
    fn plain_http_is_refused_by_github_source() {
        let dir = tempfile::tempdir().unwrap();
        let exe = installed(dir.path());
        let target = InstallTarget::detect(&exe).unwrap();
        let url = serve(|_| {});
        let prod_like = Source {
            latest_url: &url,
            ..github_source()
        };
        assert!(
            run_with(
                &prod_like,
                Platform::LinuxX86_64,
                v("0.0.2"),
                &target,
                false
            )
            .is_err()
        );
        assert!(update(&url, "9.9.9", &exe).is_ok());
    }

    #[test]
    fn real_install_sh_layout_updates_cleanly_through_bin_symlink() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let make_install_tar = |ver: &str| -> (Vec<u8>, Vec<u8>) {
            let src = dir.path().join(format!("pkg-{ver}"));
            fs::create_dir_all(&src).unwrap();
            let bin = src.join("notes");
            fs::write(&bin, format!("#!/bin/sh\necho 'notes {ver}'\n")).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(src.join("README.md"), "readme\n").unwrap();
            fs::write(src.join("LICENSE"), "license\n").unwrap();
            let out = dir.path().join(format!("notes-{ver}.tar.gz"));
            assert!(
                Command::new("tar")
                    .args(["-czf", out.to_str().unwrap(), "-C", src.to_str().unwrap()])
                    .args(["notes", "README.md", "LICENSE"])
                    .status()
                    .unwrap()
                    .success()
            );
            let bytes = fs::read(&out).unwrap();
            let digest = format!("{:x}", Sha256::digest(&bytes));
            let sums = format!("{digest}  foglio-notes-v{ver}-linux-x86_64.tar.gz\n").into_bytes();
            (bytes, sums)
        };

        let mut extra = Vec::new();
        for ver in ["0.0.1", "0.0.2"] {
            let (tar_bytes, sums_bytes) = make_install_tar(ver);
            extra.push((
                format!("/releases/download/v{ver}/foglio-notes-v{ver}-linux-x86_64.tar.gz"),
                tar_bytes,
            ));
            extra.push((format!("/releases/download/v{ver}/SHA256SUMS"), sums_bytes));
        }
        let (base, latest_url) = serve_with_extra(Platform::LinuxX86_64, extra, |_| {});

        let tools = dir.path().join("tools");
        fs::create_dir(&tools).unwrap();
        let system_path = std::env::var_os("PATH").unwrap_or_default();
        for tool in [
            "sh",
            "curl",
            "tar",
            "gzip",
            "awk",
            "cut",
            "mv",
            "ln",
            "mkdir",
            "mktemp",
            "rm",
            "pwd",
            "sha256sum",
            "shasum",
        ] {
            if let Some(found) = std::env::split_paths(&system_path)
                .map(|p| p.join(tool))
                .find(|p| p.is_file())
            {
                let _ = std::os::unix::fs::symlink(found, tools.join(tool));
            }
        }
        let uname = tools.join("uname");
        fs::write(
            &uname,
            "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n",
        )
        .unwrap();
        fs::set_permissions(&uname, fs::Permissions::from_mode(0o755)).unwrap();

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install.sh");
        let home = dir.path().join("opt/foglio");
        let bin = dir.path().join("bin");
        for ver in ["0.0.1", "0.0.2"] {
            let out = Command::new("sh")
                .arg(&script)
                .env_clear()
                .env("HOME", dir.path())
                .env("PATH", &tools)
                .env("FOGLIO_VERSION", ver)
                .env("FOGLIO_HOME", &home)
                .env("FOGLIO_BIN_DIR", &bin)
                .env("FOGLIO_RELEASES_URL", format!("{base}/releases"))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let linked_exe = bin.join("notes");
        let resolved_exe = fs::canonicalize(&linked_exe).unwrap();
        let outcome = update(&latest_url, "0.0.2", &resolved_exe).unwrap();
        let real_home = fs::canonicalize(&home).unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::Updated {
                current: v("0.0.2"),
                latest: v("9.9.9"),
                path: real_home.join("9.9.9/notes"),
            }
        );
        assert_eq!(run_version(&linked_exe).unwrap(), "notes 9.9.9");
        assert_eq!(entries(&home), ["0.0.2", "9.9.9", "current"]);
    }
}
