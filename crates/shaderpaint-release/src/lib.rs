//! Numbering, signing and describing a release: the other half of `shaderpaint_core::update`, which reads what this
//! writes. Ported from MatterLess's `matterless-release`.
//!
//! Two layers of base64: minisign's `.sig` file is already text and the manifest carries it base64'd again
//! (`tauri-plugin-updater`'s format, kept so both halves match MatterLess's).

use serde::Serialize;
use std::collections::BTreeMap;

/// What the manifest offers for one platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Platform {
    pub url: String,
    /// The whole `.sig` file, base64 again on top of minisign's own.
    pub signature: String,
}

/// The manifest, written as `latest.json`. `BTreeMap`: the same release always writes the same bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Manifest {
    pub version: String,
    pub notes: String,
    /// RFC 3339. The app ignores it; a person reading the release does not.
    pub pub_date: String,
    pub platforms: BTreeMap<String, Platform>,
}

/// How the app spells its platform: must match `shaderpaint_core::update::target()` (asserted at both ends).
pub const WINDOWS: &str = "windows-x86_64";

/// Signs `bytes` with a minisign secret key: `key` is the key file's whole text (or that text base64'd), `password`
/// what it was encrypted with (empty for none). Answers the signature as the manifest carries it.
pub fn signature(bytes: &[u8], key: &str, password: &str) -> Result<String, String> {
    use base64::Engine;
    let secret = minisign::SecretKeyBox::from_string(&key_text(key))
        .map_err(|error| format!("the signing key will not parse: {error}"))?
        .into_secret_key(Some(password.to_string()))
        .map_err(|error| format!("the signing key will not open: {error}"))?;
    let signed =
        minisign::sign(None, &secret, bytes, None, None).map_err(|error| format!("signing failed: {error}"))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(signed.into_string()))
}

/// The secret key file's text, whether the secret holds it as is or base64'd onto one line (a key file always starts
/// with its comment, so which one it is can be read rather than configured).
fn key_text(key: &str) -> String {
    use base64::Engine;
    let key: &str = key.trim();
    if key.starts_with("untrusted comment:") {
        return key.to_string();
    }
    base64::engine::general_purpose::STANDARD
        .decode(key)
        .ok()
        .and_then(|raw| String::from_utf8(raw).ok())
        .map(|text| text.trim().to_string())
        // Neither: as it came, so the error names the real problem
        .unwrap_or_else(|| key.to_string())
}

/// The manifest for one Windows installer.
pub fn manifest(version: &str, notes: &str, url: &str, signature: String) -> Manifest {
    Manifest {
        version: version.to_string(),
        notes: notes.to_string(),
        pub_date: now(),
        platforms: BTreeMap::from([(WINDOWS.to_string(), Platform { url: url.to_string(), signature })]),
    }
}

/// `v0.1.0` and `0.1.0` are the same release; the manifest carries the bare number.
pub fn version_of(tag: &str) -> &str {
    tag.strip_prefix('v').unwrap_or(tag)
}

/// Now, as RFC 3339, to the second.
fn now() -> String {
    let seconds: u64 =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or(0);
    let (time, days): (u64, u64) = (seconds % 86_400, seconds / 86_400);
    let (hour, minute, second): (u64, u64, u64) = (time / 3600, (time % 3600) / 60, time % 60);
    let (year, month, day): (i64, u32, u32) = civil(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Days since the epoch as a calendar date (Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let shifted: i64 = days + 719_468;
    let era: i64 = shifted.div_euclid(146_097);
    let doe: i64 = shifted.rem_euclid(146_097);
    let yoe: i64 = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year: i64 = yoe + era * 400;
    let doy: i64 = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp: i64 = (5 * doy + 2) / 153;
    let day: u32 = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month: u32 = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    /// A key made for the test: nothing real is ever in the tree.
    fn keypair() -> (String, String, String) {
        guarded("a test password")
    }

    fn guarded(password: &str) -> (String, String, String) {
        let pair = minisign::KeyPair::generate_encrypted_keypair(Some(password.to_string())).expect("a pair");
        (
            pair.sk.to_box(None).expect("a secret key box").to_string(),
            pair.pk.to_box().expect("a public key box").to_string(),
            password.to_string(),
        )
    }

    /// What the app does with the two fields: base64 off the outside, then minisign's own.
    fn accepts(public: &str, signed: &str, bytes: &[u8]) -> Result<(), String> {
        let decode = |value: &str| -> Result<String, String> {
            let raw: Vec<u8> =
                base64::engine::general_purpose::STANDARD.decode(value.trim()).map_err(|error| error.to_string())?;
            String::from_utf8(raw).map_err(|error| error.to_string())
        };
        let key = minisign_verify::PublicKey::decode(&decode(public)?).map_err(|error| error.to_string())?;
        let signature = minisign_verify::Signature::decode(&decode(signed)?).map_err(|error| error.to_string())?;
        key.verify(bytes, &signature, true).map_err(|error| error.to_string())
    }

    /// The public key as the app carries it (`update::PUBKEY`): base64 on top of minisign's own.
    fn as_the_app_holds_it(public: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(public)
    }

    #[test]
    fn what_is_signed_here_verifies_there() {
        let (secret, public, password) = keypair();
        let installer: &[u8] = b"MZ\x90\x00 a setup program, near enough";
        let signed: String = signature(installer, &secret, &password).expect("a signature");
        accepts(&as_the_app_holds_it(&public), &signed, installer).expect("it verifies");
    }

    #[test]
    fn a_tampered_download_is_refused() {
        let (secret, public, password) = keypair();
        let signed: String = signature(b"the real installer", &secret, &password).expect("a signature");
        assert!(accepts(&as_the_app_holds_it(&public), &signed, b"something else").is_err());
    }

    #[test]
    fn another_key_is_refused() {
        let (secret, _, password) = keypair();
        let (_, stranger, _) = keypair();
        let installer: &[u8] = b"MZ the installer";
        let signed: String = signature(installer, &secret, &password).expect("a signature");
        assert!(accepts(&as_the_app_holds_it(&stranger), &signed, installer).is_err());
    }

    #[test]
    fn the_key_is_taken_either_way_round() {
        let (secret, public, password) = keypair();
        let folded: String = base64::engine::general_purpose::STANDARD.encode(&secret);
        assert_ne!(folded, secret);
        let installer: &[u8] = b"MZ the installer";
        let whole: String = signature(installer, &secret, &password).expect("a signature");
        let encoded: String = signature(installer, &folded, &password).expect("a signature");
        for signed in [whole, encoded] {
            accepts(&as_the_app_holds_it(&public), &signed, installer).expect("it verifies");
        }
    }

    #[test]
    fn a_key_that_is_neither_says_so() {
        let why: String = signature(b"anything", "not a key at all", "password").expect_err("it refuses");
        assert!(why.starts_with("the signing key"), "{why}");
    }

    #[test]
    fn a_key_with_no_passphrase_signs() {
        let (secret, public, _) = guarded("");
        let installer: &[u8] = b"MZ the installer";
        let signed: String = signature(installer, &secret, "").expect("a signature");
        accepts(&as_the_app_holds_it(&public), &signed, installer).expect("it verifies");
    }

    #[test]
    fn the_wrong_password_will_not_sign() {
        let (secret, _, _) = keypair();
        let why: String = signature(b"anything", &secret, "not the password").expect_err("it refuses");
        assert!(why.contains("will not open"), "{why}");
    }

    /// The field names are the contract with the app.
    #[test]
    fn the_manifest_has_the_fields_the_app_reads() {
        let written: Manifest = manifest("0.1.6", "what changed", "https://example.invalid/setup.exe", "c2ln".into());
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&written).expect("it serialises")).expect("it parses");
        assert_eq!(json["version"], "0.1.6");
        assert_eq!(json["notes"], "what changed");
        let platform: &serde_json::Value = &json["platforms"][WINDOWS];
        assert_eq!(platform["url"], "https://example.invalid/setup.exe");
        assert_eq!(platform["signature"], "c2ln");
        assert!(json["pub_date"].as_str().is_some_and(|date| date.ends_with('Z')), "{json}");
    }

    #[test]
    fn a_tag_is_read_as_a_version() {
        assert_eq!(version_of("v0.1.6"), "0.1.6");
        assert_eq!(version_of("0.1.6"), "0.1.6");
    }

    #[test]
    fn the_epoch_and_a_leap_day_land_where_they_should() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(59), (1970, 3, 1));
        assert_eq!(civil(19_782), (2024, 2, 29));
        assert_eq!(civil(20_000), (2024, 10, 4));
    }
}
