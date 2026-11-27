//! Looking for a newer build and installing the one the user accepts. Ported from MatterLess's `update.rs` (itself
//! `tauri-plugin-updater`'s manifest, platform key, minisign check and installer arguments); `shaderpaint-release`
//! writes what this reads.
//!
//! - Checked once at start-up, in the background (and on Help → Check for updates).
//! - Offered, never taken: nothing downloads until the user accepts.
//! - A dev build never asks (unsigned, versioned by the workspace). For tests, a debug build takes a local manifest
//!   and key from `SHADERPAINT_UPDATE_MANIFEST` / `SHADERPAINT_UPDATE_PUBKEY` and then never runs the installer;
//!   release builds ignore both.

use std::io::Read;
use std::path::PathBuf;

use serde::Deserialize;

/// Where the manifest lives.
pub const ENDPOINT: &str = "https://github.com/gaetan-deturche/ShaderPaint/releases/latest/download/latest.json";

/// The key releases are signed with (public: the private half is only in the repository's secrets).
pub const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEIzMjQ1MDNCRjFFNjg5ODMKUldTRGllYnhPMUFrcytxNnZwY09pcy92MUlXb05SNHRNN2lHbDhSUU9QM2NkdVpmeUVXMC82d2QK";

/// What the manifest offers for one platform.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Platform {
    pub url: String,
    /// The `.sig` file's whole contents, base64 again on top of minisign's own.
    pub signature: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub platforms: std::collections::HashMap<String, Platform>,
}

/// A newer build, and where to get it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    pub url: String,
    pub signature: String,
    /// What the release says about itself (empty when nothing).
    pub notes: String,
}

/// This build's manifest key: `windows-x86_64` and friends, as the release spells them.
pub fn target() -> Option<String> {
    let os: &str = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        return None;
    };
    let arch: &str = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86") {
        "i686"
    } else if cfg!(target_arch = "arm") {
        "armv7"
    } else {
        return None;
    };
    Some(format!("{os}-{arch}"))
}

/// Whether `theirs` is worth offering over `ours`: only forwards (a pulled release must not walk installs back), and
/// an unparseable version is never an upgrade.
pub fn newer(theirs: &str, ours: &str) -> bool {
    match (semver::Version::parse(theirs), semver::Version::parse(ours)) {
        (Ok(theirs), Ok(ours)) => theirs > ours,
        _ => false,
    }
}

/// What a manifest offers this build, if anything.
pub fn offered(manifest: &Manifest, target: &str, ours: &str) -> Option<Offer> {
    if !newer(&manifest.version, ours) {
        return None;
    }
    let platform: &Platform = manifest.platforms.get(target)?;
    Some(Offer {
        version: manifest.version.clone(),
        url: platform.url.clone(),
        signature: platform.signature.clone(),
        notes: manifest.notes.clone().unwrap_or_default(),
    })
}

/// A debug build's test manifest (a path or URL): `SHADERPAINT_UPDATE_MANIFEST`. Always None in release builds.
pub fn test_manifest() -> Option<String> {
    if cfg!(debug_assertions) { std::env::var("SHADERPAINT_UPDATE_MANIFEST").ok() } else { None }
}

/// Whether to look at start-up: release builds, and debug builds given a test manifest.
pub fn asks() -> bool {
    !cfg!(debug_assertions) || test_manifest().is_some()
}

fn endpoint() -> String {
    test_manifest().unwrap_or_else(|| ENDPOINT.to_string())
}

fn pubkey() -> String {
    let test_key: Option<String> =
        if cfg!(debug_assertions) { std::env::var("SHADERPAINT_UPDATE_PUBKEY").ok() } else { None };
    test_key.unwrap_or_else(|| PUBKEY.to_string())
}

/// Checks that `bytes` is what the key's holder signed: before anything is written or run. Key and signature are
/// base64 on top of minisign's own encoding.
pub fn verified(bytes: &[u8], signature: &str, pubkey: &str) -> Result<(), String> {
    use base64::Engine;
    let decode = |what: &str, value: &str| -> Result<String, String> {
        let raw: Vec<u8> = base64::engine::general_purpose::STANDARD
            .decode(value.trim())
            .map_err(|error| format!("the {what} is not base64: {error}"))?;
        String::from_utf8(raw).map_err(|error| format!("the {what} is not text: {error}"))
    };
    let key = minisign_verify::PublicKey::decode(&decode("public key", pubkey)?)
        .map_err(|error| format!("the public key will not load: {error}"))?;
    let signature = minisign_verify::Signature::decode(&decode("signature", signature)?)
        .map_err(|error| format!("the signature will not load: {error}"))?;
    key.verify(bytes, &signature, true).map_err(|error| format!("the download is not what was signed: {error}"))
}

/// What the downloaded file is, from its first bytes (a URL can say anything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installer {
    /// The NSIS setup the release builds.
    Nsis,
    Msi,
}

impl Installer {
    pub fn extension(self) -> &'static str {
        match self {
            Installer::Nsis => "exe",
            Installer::Msi => "msi",
        }
    }
}

pub fn kind_of(bytes: &[u8]) -> Option<Installer> {
    // `MZ`: every Windows executable's DOS header
    if bytes.starts_with(b"MZ") {
        return Some(Installer::Nsis);
    }
    // A compound-file header: an MSI
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return Some(Installer::Msi);
    }
    None
}

/// The NSIS installer's arguments (`packaging/shaderpaint.nsi`): passive, replacing a build, restart afterwards.
pub fn nsis_arguments() -> Vec<String> {
    vec!["/P".to_string(), "/UPDATE".to_string(), "/R".to_string(), "/ARGS".to_string()]
}

/// One GET (https), or in a debug build a local file (test manifests).
pub fn fetch(url: &str) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        if !cfg!(debug_assertions) {
            return Err(format!("{url} is not a web address"));
        }
        return std::fs::read(url).map_err(|error| format!("could not read {url}: {error}"));
    }
    let agent: ureq::Agent =
        ureq::AgentBuilder::new().user_agent(concat!("ShaderPaint/", env!("CARGO_PKG_VERSION"))).build();
    let response: ureq::Response = agent.get(url).call().map_err(|error| format!("{url}: {error}"))?;
    let mut bytes: Vec<u8> = Vec::new();
    response.into_reader().read_to_end(&mut bytes).map_err(|error| format!("{url}: {error}"))?;
    Ok(bytes)
}

/// Asks the release what the newest build is (blocking: run it off the UI thread).
pub fn look(ours: &str) -> Result<Option<Offer>, String> {
    let target: String = target().ok_or("no manifest key for this platform")?;
    let body: Vec<u8> = fetch(&endpoint())?;
    let manifest: Manifest =
        serde_json::from_slice(&body).map_err(|error| format!("the manifest will not parse: {error}"))?;
    Ok(offered(&manifest, &target, ours))
}

/// Fetches the installer, checks it against the key, and only then writes it to the temp folder: unverified bytes
/// never leave this function (blocking).
pub fn download(offer: &Offer) -> Result<(PathBuf, Installer), String> {
    let bytes: Vec<u8> = fetch(&offer.url)?;
    verified(&bytes, &offer.signature, &pubkey())?;
    let kind: Installer = kind_of(&bytes).ok_or("what was downloaded is not an installer this knows how to run")?;
    let path: PathBuf = std::env::temp_dir().join(format!("ShaderPaint-{}-update.{}", offer.version, kind.extension()));
    std::fs::write(&path, &bytes).map_err(|error| format!("could not write the installer: {error}"))?;
    Ok((path, kind))
}

/// Starts the verified installer (the app has cleaned up and exits right after: the installer waits for this exe's
/// file, and `/R` starts the new build). A debug build with a test manifest only says what it would run.
#[cfg(windows)]
pub fn run_installer(path: &std::path::Path, kind: Installer) -> Result<String, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;
    use windows::core::PCWSTR;

    let arguments: String = match kind {
        Installer::Nsis => nsis_arguments().join(" "),
        Installer::Msi => format!("/i \"{}\" /passive /promptrestart", path.display()),
    };
    let runs: PathBuf = match kind {
        Installer::Nsis => path.to_path_buf(),
        Installer::Msi => PathBuf::from("msiexec.exe"),
    };
    let said: String = format!("{} {arguments}", runs.display());
    if test_manifest().is_some() {
        return Ok(format!("test manifest: would run {said}"));
    }
    let wide = |text: &std::ffi::OsStr| -> Vec<u16> { text.encode_wide().chain(std::iter::once(0)).collect() };
    let file: Vec<u16> = wide(runs.as_os_str());
    let parameters: Vec<u16> = wide(std::ffi::OsStr::new(&arguments));
    let open: Vec<u16> = wide(std::ffi::OsStr::new("open"));
    let outcome = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(open.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOW,
        )
    };
    // An error is a value of 32 or below
    if outcome.0 as isize <= 32 {
        return Err(format!("the installer would not start: {}", std::io::Error::last_os_error()));
    }
    Ok(format!("ran {said}"))
}

#[cfg(not(windows))]
pub fn run_installer(_path: &std::path::Path, _kind: Installer) -> Result<String, String> {
    Err("this platform has no installer to run".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn manifest(version: &str) -> Manifest {
        let mut platforms = std::collections::HashMap::new();
        platforms.insert(
            "windows-x86_64".to_string(),
            Platform { url: "https://example.invalid/setup.exe".to_string(), signature: "c2ln".to_string() },
        );
        Manifest { version: version.to_string(), notes: None, platforms }
    }

    /// A (secret key, the app's spelling of its public key) pair made for the test.
    fn keypair() -> (minisign::SecretKey, String) {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().expect("a pair");
        let public: String = pair.pk.to_box().expect("a public key box").to_string();
        (pair.sk, base64::engine::general_purpose::STANDARD.encode(public))
    }

    /// A signature as the manifest carries it (what `shaderpaint-release` writes).
    fn signed(secret: &minisign::SecretKey, bytes: &[u8]) -> String {
        let signature = minisign::sign(None, secret, bytes, None, None).expect("a signature");
        base64::engine::general_purpose::STANDARD.encode(signature.into_string())
    }

    /// The manifest as the release writes it.
    #[test]
    fn the_release_manifest_parses() {
        let written: &str = r#"{
            "version": "0.1.6",
            "notes": "what changed",
            "pub_date": "2026-11-27T10:00:00Z",
            "platforms": {
                "windows-x86_64": {
                    "signature": "dW50cnVzdGVk",
                    "url": "https://example.invalid/ShaderPaint-0.1.6-setup.exe"
                }
            }
        }"#;
        let manifest: Manifest = serde_json::from_str(written).expect("the manifest parses");
        assert_eq!(manifest.version, "0.1.6");
        let offer: Offer = offered(&manifest, "windows-x86_64", "0.1.5").expect("an offer");
        assert_eq!(offer.version, "0.1.6");
        assert_eq!(offer.notes, "what changed");
        assert!(offer.url.ends_with("0.1.6-setup.exe"));
        assert_eq!(offered(&manifest, "darwin-aarch64", "0.1.5"), None);
        // Notes and platforms are optional; a version isn't
        let bare: Manifest = serde_json::from_str(r#"{"version": "0.2.0"}"#).expect("it parses");
        assert!(bare.platforms.is_empty() && bare.notes.is_none());
        assert!(serde_json::from_str::<Manifest>(r#"{"notes": "x"}"#).is_err());
    }

    #[test]
    fn only_a_newer_build_is_offered() {
        assert!(newer("0.1.6", "0.1.5"));
        assert!(newer("0.2.0", "0.1.9"));
        assert!(newer("0.10.0", "0.9.0"), "numeric, not string order");
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.1.5", "0.1.5"), "the same build is not an upgrade");
        assert!(!newer("0.1.4", "0.1.5"), "an older build is not an upgrade");
        assert!(newer("0.1.6", "0.1.6-rc.1"));
        assert!(!newer("0.1.6-rc.1", "0.1.6"));
        assert_eq!(offered(&manifest("0.1.5"), "windows-x86_64", "0.1.5"), None);
        assert_eq!(offered(&manifest("0.1.0"), "windows-x86_64", "0.1.5"), None);
    }

    #[test]
    fn an_unreadable_version_is_not_an_upgrade() {
        assert!(!newer("latest", "0.1.5"));
        assert!(!newer("", "0.1.5"));
        assert!(!newer("v0.1.6", "0.1.5"), "the manifest carries the bare number");
        assert!(!newer("0.1.6", "not-a-version"));
    }

    #[test]
    fn the_platform_key_is_the_one_the_release_writes() {
        let key: String = target().expect("this platform has a key");
        #[cfg(all(windows, target_arch = "x86_64"))]
        assert_eq!(key, "windows-x86_64");
        assert!(key.contains('-'), "{key}");
    }

    #[test]
    fn a_signed_download_is_accepted() {
        let (secret, public) = keypair();
        let installer: &[u8] = b"MZ\x90\x00 the installer";
        verified(installer, &signed(&secret, installer), &public).expect("it verifies");
    }

    #[test]
    fn a_tampered_download_is_refused() {
        let (secret, public) = keypair();
        let signature: String = signed(&secret, b"MZ the real installer");
        let why: String = verified(b"MZ the real installer, changed", &signature, &public).expect_err("refused");
        assert!(why.contains("not what was signed"), "{why}");
    }

    #[test]
    fn another_key_is_refused() {
        let (secret, _) = keypair();
        let (_, stranger) = keypair();
        let installer: &[u8] = b"MZ the installer";
        assert!(verified(installer, &signed(&secret, installer), &stranger).is_err());
        // Nor is the app's own key for something a stranger signed
        assert!(verified(installer, &signed(&secret, installer), PUBKEY).is_err());
    }

    /// Rubbish fails on the signature, and the real key loads (so the failure is the signature's).
    #[test]
    fn an_unsigned_download_is_refused() {
        let why: String = verified(b"a file", "bm90LWEtc2lnbmF0dXJl", PUBKEY).expect_err("refused");
        assert!(why.contains("signature"), "the key failed to load, so nothing was really tested: {why}");
    }

    #[test]
    fn an_installer_is_recognised_by_its_bytes() {
        assert_eq!(kind_of(b"MZ\x90\x00rest"), Some(Installer::Nsis));
        assert_eq!(kind_of(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00]), Some(Installer::Msi));
        assert_eq!(kind_of(b"<html>not an installer"), None);
        assert_eq!(kind_of(b""), None);
    }

    /// A dev build never looks on its own (without a test manifest), a release build always does.
    #[test]
    fn a_dev_build_does_not_ask() {
        if std::env::var_os("SHADERPAINT_UPDATE_MANIFEST").is_none() {
            assert_eq!(asks(), !cfg!(debug_assertions));
        }
    }

    #[test]
    fn a_web_address_is_needed_outside_tests() {
        let outcome: Result<Vec<u8>, String> = fetch("Z:\\nowhere\\latest.json");
        let why: String = outcome.expect_err("no such file");
        if cfg!(debug_assertions) {
            assert!(why.contains("could not read"), "{why}");
        } else {
            assert!(why.contains("not a web address"), "{why}");
        }
    }
}
