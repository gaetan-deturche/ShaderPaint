//! What the release offers, and whether this build understands it (ported from MatterLess's `what_update`).
//!
//! Against the real endpoint, read-only (`--verify` also fetches the installer, checks it and drops it):
//!
//!     cargo run -p shaderpaint --example what_update [-- --verify]
//!
//! Against files on disk, which is how the release workflow checks what it is about to publish:
//!
//!     cargo run -p shaderpaint --example what_update -- --manifest latest.json --installer setup.exe [--pubkey <b64>]
//!
//! `--pubkey` defaults to the app's own key; pass one only to rehearse with a throwaway key.

use shaderpaint_core::update;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let asked: Asked = Asked::read();
    let target: String = update::target().unwrap_or_else(|| "<none for this platform>".to_string());
    println!("this build is {VERSION} and looks for {target}");

    let body: String = match &asked.manifest {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(body) => {
                println!("reading {path}");
                body
            }
            Err(error) => return eprintln!("could not read {path}: {error}"),
        },
        None => match update::fetch(update::ENDPOINT).map(String::from_utf8) {
            Ok(Ok(body)) => body,
            Ok(Err(error)) => return eprintln!("the manifest is not text: {error}"),
            Err(error) => return eprintln!("{error}"),
        },
    };

    let manifest: update::Manifest = match serde_json::from_str(&body) {
        Ok(manifest) => manifest,
        Err(error) => {
            eprintln!("the manifest does not parse as this build expects: {error}");
            eprintln!("it begins: {}", body.chars().take(120).collect::<String>());
            return;
        }
    };
    println!("the newest build is {}", manifest.version);
    let mut keys: Vec<&String> = manifest.platforms.keys().collect();
    keys.sort();
    println!("it carries: {keys:?}");
    match manifest.platforms.get(&target) {
        Some(platform) => println!("this platform has an installer ({} bytes of signature)", platform.signature.len()),
        None => println!("this platform has nothing in the manifest"),
    }
    match manifest.notes.as_deref().map(str::trim).unwrap_or_default() {
        "" => println!("it says nothing about itself: the offer will have no \"What's new\""),
        notes => println!(
            "the change list is {} line(s), beginning {:?}",
            notes.lines().count(),
            notes.lines().next().unwrap_or_default()
        ),
    }
    match update::offered(&manifest, &target, VERSION) {
        Some(offer) => println!("would offer {}", offer.version),
        None => println!("nothing to offer: this build is already the newest"),
    }

    let Some(platform) = manifest.platforms.get(&target) else {
        return;
    };
    let bytes: Vec<u8> = match &asked.installer {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => {
                println!("reading {path}");
                bytes
            }
            Err(error) => return eprintln!("could not read {path}: {error}"),
        },
        None if !asked.verify => {
            println!("pass --verify to check the signature against the real installer");
            return;
        }
        None => {
            println!("fetching {}", platform.url);
            match update::fetch(&platform.url) {
                Ok(bytes) => bytes,
                Err(error) => return eprintln!("{error}"),
            }
        }
    };
    println!("{} bytes, looks like {:?}", bytes.len(), update::kind_of(&bytes));
    let pubkey: &str = asked.pubkey.as_deref().unwrap_or(update::PUBKEY);
    match update::verified(&bytes, &platform.signature, pubkey) {
        Ok(()) => println!("SIGNED: the installer is what this key's holder signed"),
        Err(error) => eprintln!("REFUSED: {error}"),
    }
}

#[derive(Default)]
struct Asked {
    manifest: Option<String>,
    installer: Option<String>,
    pubkey: Option<String>,
    verify: bool,
}

impl Asked {
    fn read() -> Self {
        let mut asked: Asked = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--manifest" => asked.manifest = args.next(),
                "--installer" => asked.installer = args.next(),
                "--pubkey" => asked.pubkey = args.next(),
                "--verify" => asked.verify = true,
                other => eprintln!("ignoring {other}"),
            }
        }
        asked
    }
}
