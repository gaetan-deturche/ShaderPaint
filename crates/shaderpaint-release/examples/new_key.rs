//! Makes the release signing key: writes `shaderpaint.key` (the encrypted secret key file), `password.txt` (a random
//! password) and `shaderpaint.pub` into a folder outside every repository, and prints only the public key as the app
//! carries it (`update::PUBKEY`). Never overwrites: a new key means every install out there refuses the next release.
//!
//!     cargo run -p shaderpaint-release --example new_key -- %USERPROFILE%\.shaderpaint\signing

use std::path::PathBuf;

fn main() {
    use base64::Engine;
    let folder: PathBuf = std::env::args().nth(1).map(PathBuf::from).expect("usage: new_key <folder>");
    let (secret_path, password_path, public_path): (PathBuf, PathBuf, PathBuf) =
        (folder.join("shaderpaint.key"), folder.join("password.txt"), folder.join("shaderpaint.pub"));
    for path in [&secret_path, &password_path, &public_path] {
        assert!(!path.exists(), "{} exists: refusing to replace a key", path.display());
    }
    std::fs::create_dir_all(&folder).expect("the folder");

    let mut random: [u8; 24] = [0; 24];
    getrandom::fill(&mut random).expect("random bytes");
    let password: String = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    let pair = minisign::KeyPair::generate_encrypted_keypair(Some(password.clone())).expect("a keypair");
    let secret: String = pair.sk.to_box(Some("ShaderPaint release signing key")).expect("a secret key box").to_string();
    let public: String = pair.pk.to_box().expect("a public key box").to_string();

    std::fs::write(&secret_path, &secret).expect("write the secret key");
    std::fs::write(&password_path, &password).expect("write the password");
    std::fs::write(&public_path, &public).expect("write the public key");
    eprintln!("wrote {}, {} and {}", secret_path.display(), password_path.display(), public_path.display());
    println!("{}", base64::engine::general_purpose::STANDARD.encode(&public));
}
