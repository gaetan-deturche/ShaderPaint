//! A minisign key pair for rehearsing a release, never the real key: prints the secret key file, `---`, then the
//! public key as the app carries it (base64 on top of minisign's own, `update::PUBKEY`'s and `what_update --pubkey`'s
//! spelling).
//!
//!     cargo run -p shaderpaint-release --example a_throwaway_key [password]

fn main() {
    use base64::Engine;
    let password: String = std::env::args().nth(1).unwrap_or_else(|| "rehearsal".to_string());
    let pair = minisign::KeyPair::generate_encrypted_keypair(Some(password.clone())).expect("a keypair");
    let secret: String = pair.sk.to_box(None).expect("a secret key box").to_string();
    let public: String = pair.pk.to_box().expect("a public key box").to_string();
    print!("{secret}");
    println!("---");
    println!("{}", base64::engine::general_purpose::STANDARD.encode(&public));
    eprintln!("password: {password}");
}
