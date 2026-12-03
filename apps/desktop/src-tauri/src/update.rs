//! Release checks. The app never self-updates; it only points the user at a
//! newer release page, and only trusts that page when the release carries a
//! valid minisign signature from `docs/foglio-release.pub` over a matching
//! `release.txt` tag. HTTP runs on blocking workers like all I/O here.

use super::*;
use minisign_verify::{PublicKey, Signature};
use std::{io::Read, time::Duration};

pub(crate) const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/acramatte/foglio/releases/latest";
const ALLOWED_RELEASE_URL_PREFIX: &str = "https://github.com/acramatte/foglio/releases/tag/v";
const RELEASE_PUBLIC_KEY_FILE: &str = include_str!("../../../../docs/foglio-release.pub");

const MANIFEST_ASSET: &str = "release.txt";
const SIGNATURE_ASSET: &str = "release.txt.minisig";
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureState {
    /// The release carried a signature that verifies against the release key.
    Verified,
    /// No signature assets were published (legacy releases predating signing).
    Unsigned,
    /// Signature assets exist but fail verification: never link this release.
    Tampered,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub signature: SignatureState,
}

fn release_public_key() -> PublicKey {
    PublicKey::decode(RELEASE_PUBLIC_KEY_FILE)
        .expect("docs/foglio-release.pub must contain a valid minisign public key")
}

/// The tauri command wrapper lives in commands.rs; this is its blocking body.
pub fn latest_release(url: &str, current: &str) -> Result<Option<UpdateInfo>> {
    let body = fetch(url)?;
    Ok(release_from_json(&body, current, fetch))
}

fn fetch(url: &str) -> Result<String> {
    let agent = ureq::AgentBuilder::new()
        .https_only(true)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .user_agent("foglio-desktop")
        .build();
    let response = agent
        .get(url)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(err)?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(err)?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(err("release metadata exceeds size limit"));
    }
    String::from_utf8(bytes).map_err(err)
}

fn asset_url(body: &serde_json::Value, name: &str) -> Option<String> {
    body["assets"].as_array()?.iter().find_map(|asset| {
        if asset["name"].as_str()? != name {
            return None;
        }
        asset["browser_download_url"].as_str().map(str::to_string)
    })
}

fn verify_release_signature(
    public_key: &PublicKey,
    tag: &str,
    manifest: &str,
    signature: &str,
) -> bool {
    if manifest.trim() != tag {
        return false;
    }
    let Ok(signature) = Signature::decode(signature) else {
        return false;
    };
    public_key
        .verify(manifest.as_bytes(), &signature, false)
        .is_ok()
}

fn release_from_json(
    body: &str,
    current: &str,
    fetch_asset: impl Fn(&str) -> Result<String>,
) -> Option<UpdateInfo> {
    let release: serde_json::Value = serde_json::from_str(body).ok()?;
    if release["draft"].as_bool().unwrap_or(true) || release["prerelease"].as_bool().unwrap_or(true)
    {
        return None;
    }
    let tag = release["tag_name"].as_str()?;
    let url = release["html_url"].as_str()?;
    if !url.starts_with(ALLOWED_RELEASE_URL_PREFIX) {
        return None;
    }
    let version = tag.strip_prefix('v')?;
    if !newer_version(version, current)? {
        return None;
    }
    let public_key = release_public_key();
    let signature = match (
        asset_url(&release, MANIFEST_ASSET),
        asset_url(&release, SIGNATURE_ASSET),
    ) {
        (Some(manifest_url), Some(signature_url)) => {
            let verified = (|| {
                let manifest = fetch_asset(&manifest_url).ok()?;
                let signature = fetch_asset(&signature_url).ok()?;
                Some(verify_release_signature(
                    &public_key,
                    tag,
                    &manifest,
                    &signature,
                ))
            })()
            .unwrap_or(false);
            if verified {
                SignatureState::Verified
            } else {
                SignatureState::Tampered
            }
        }
        _ => SignatureState::Unsigned,
    };
    Some(UpdateInfo {
        version: version.into(),
        url: url.into(),
        signature,
    })
}

fn newer_version(candidate: &str, current: &str) -> Option<bool> {
    fn parts(version: &str) -> Option<[u64; 3]> {
        let parse_part = |part: &str| -> Option<u64> {
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let mut iter = version.split('.');
        let parsed = [
            parse_part(iter.next()?)?,
            parse_part(iter.next()?)?,
            parse_part(iter.next()?)?,
        ];
        iter.next().is_none().then_some(parsed)
    }
    Some(parts(candidate)? > parts(current)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUBLIC_KEY: &str = "RWT7HHo9QQLZaqz3YPuwDsCbx9FEDbX62A4EbY3axnm2y8LwGgeFmzWp";
    const TEST_SIGNATURE: &str = "untrusted comment: \nRUT7HHo9QQLZajXArKJJytC3k4glFY9F5prRPMoa+0FF+VPQop8R3bIreLG4b+/d4d6uHLlqn0VmlOT7vzLMMY8whtGiNGBI9gY=\ntrusted comment: timestamp:1789461107\nd7jfKt24LHagThPUwTdJ1GLtsBLFBtRnmaUT1LxNcxWRz9GunFEQiG/Jj3fWRKaAq/MgNRT+OSbe1VGbDu8xAQ==\n";

    fn release_json_with_url(
        tag: &str,
        html_url: &str,
        draft: bool,
        prerelease: bool,
        assets: &[(&str, &str)],
    ) -> String {
        let assets: Vec<_> = assets
            .iter()
            .map(|(name, url)| {
                serde_json::json!({
                    "name": name,
                    "browser_download_url": url,
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag,
            "html_url": html_url,
            "draft": draft,
            "prerelease": prerelease,
            "assets": assets,
        })
        .to_string()
    }

    fn release_json(tag: &str, draft: bool, prerelease: bool, assets: &[(&str, &str)]) -> String {
        release_json_with_url(
            tag,
            "https://github.com/acramatte/foglio/releases/tag/v9.9.9",
            draft,
            prerelease,
            assets,
        )
    }

    fn release(tag: &str, assets: &[(&str, &str)]) -> String {
        release_json(tag, false, false, assets)
    }

    fn no_fetch(_url: &str) -> Result<String> {
        unreachable!("unexpected asset fetch")
    }

    #[test]
    fn embedded_release_public_key_decodes() {
        let _ = release_public_key();
    }

    #[test]
    fn newer_patch_minor_and_major_versions_are_reported() {
        assert!(newer_version("0.2.2", "0.2.1").unwrap());
        assert!(newer_version("0.3.0", "0.2.1").unwrap());
        assert!(newer_version("1.0.0", "0.2.1").unwrap());
        assert!(!newer_version("0.2.1", "0.2.1").unwrap());
        assert!(!newer_version("0.2.0", "0.2.1").unwrap());
        assert!(!newer_version("0.1.9", "0.2.1").unwrap());
    }

    #[test]
    fn malformed_versions_are_never_compared() {
        assert!(newer_version("0.2", "0.2.1").is_none());
        assert!(newer_version("0.2.1-beta", "0.2.1").is_none());
        assert!(newer_version("x.y.z", "0.2.1").is_none());
        assert!(newer_version("0.2.1.1", "0.2.1").is_none());
        assert!(newer_version("+0.2.2", "0.2.1").is_none());
        assert!(newer_version("0.2.1", "").is_none());
    }

    #[test]
    fn unsigned_newer_release_is_reported_without_signature() {
        let update = release_from_json(&release("v0.3.0", &[]), "0.2.1", no_fetch).unwrap();
        assert_eq!(update.signature, SignatureState::Unsigned);
        assert_eq!(update.version, "0.3.0");
        assert_eq!(
            update.url,
            "https://github.com/acramatte/foglio/releases/tag/v9.9.9"
        );
    }

    #[test]
    fn draft_prerelease_same_older_untrusted_url_or_malformed_payloads_are_silent() {
        assert!(release_from_json(&release("v0.2.1", &[]), "0.2.1", no_fetch).is_none());
        assert!(release_from_json(&release("v0.2.0", &[]), "0.2.1", no_fetch).is_none());
        assert!(
            release_from_json(&release_json("v0.3.0", true, false, &[]), "0.2.1", no_fetch)
                .is_none()
        );
        assert!(
            release_from_json(&release_json("v0.3.0", false, true, &[]), "0.2.1", no_fetch)
                .is_none()
        );
        assert!(release_from_json(&release("0.3.0-rc1", &[]), "0.2.1", no_fetch).is_none());
        assert!(
            release_from_json(
                &release_json_with_url("v0.3.0", "https://evil.example/v0.3.0", false, false, &[]),
                "0.2.1",
                no_fetch,
            )
            .is_none()
        );
        assert!(
            release_from_json(
                &release_json_with_url(
                    "v0.3.0",
                    "http://github.com/acramatte/foglio/releases/tag/v0.3.0",
                    false,
                    false,
                    &[]
                ),
                "0.2.1",
                no_fetch,
            )
            .is_none()
        );
        assert!(release_from_json("not json", "0.2.1", no_fetch).is_none());
        assert!(release_from_json("{}", "0.2.1", no_fetch).is_none());
    }

    #[test]
    fn plain_http_is_refused_at_transport_layer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        assert!(latest_release(&url, "0.2.1").is_err());
    }

    #[test]
    fn asset_urls_are_matched_by_name_only() {
        let body: serde_json::Value = serde_json::from_str(&release(
            "v0.3.0",
            &[
                ("foglio_0.3.0_amd64.deb", "https://x/deb"),
                ("release.txt", "https://x/manifest"),
            ],
        ))
        .unwrap();
        assert_eq!(
            asset_url(&body, "release.txt").as_deref(),
            Some("https://x/manifest")
        );
        assert_eq!(asset_url(&body, "release.txt.minisig"), None);
    }

    #[test]
    fn test_signature_verifies_only_for_matching_tag_and_manifest() {
        let key = PublicKey::from_base64(TEST_PUBLIC_KEY).unwrap();
        assert!(verify_release_signature(
            &key,
            "v0.3.0",
            "v0.3.0\n",
            TEST_SIGNATURE
        ));
        assert!(!verify_release_signature(
            &key,
            "v0.4.0",
            "v0.3.0\n",
            TEST_SIGNATURE
        ));
    }

    #[test]
    fn tampered_manifest_or_signature_fails() {
        let key = PublicKey::from_base64(TEST_PUBLIC_KEY).unwrap();
        assert!(!verify_release_signature(
            &key,
            "v0.4.0",
            "v0.4.0\n",
            TEST_SIGNATURE
        ));
        assert!(!verify_release_signature(
            &key,
            "v0.3.0",
            "v0.3.0",
            TEST_SIGNATURE
        ));
        assert!(!verify_release_signature(
            &key,
            "v0.3.0",
            "v0.3.0\n",
            "untrusted comment: \nRUT7HHo9QQLZajXArKJJytC3k4glFY9F5prRPMoa+0FF+VPQop8R3bIreLG4b+/d4d6uHLlqn0VmlOT7vzLMMY8whtGiNGBI9gY=\n"
        ));
        assert!(!verify_release_signature(
            &release_public_key(),
            "v0.3.0",
            "v0.3.0\n",
            TEST_SIGNATURE
        ));
        assert!(!verify_release_signature(
            &key,
            "v0.3.0",
            "v0.3.0\n",
            "not a signature"
        ));
    }
}
