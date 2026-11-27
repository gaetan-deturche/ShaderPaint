//! Signs an installer and writes the manifest the app updates from (run by the release workflow):
//!
//! ```text
//! shaderpaint-release --installer <path> --tag v0.1.0 --url <where it will be>
//!                     [--notes <text> | --notes-file <path>] [--out latest.json]
//! ```
//!
//! The key comes from the environment, never the command line (visible to the machine and the CI log):
//! `SHADERPAINT_SIGNING_KEY` = the minisign secret key file's contents, `SHADERPAINT_SIGNING_KEY_PASSWORD` = its
//! password (absent = empty).

fn main() {
    if let Err(why) = run() {
        eprintln!("{why}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let asked: Asked = Asked::from(std::env::args().skip(1))?;
    let key: String = env("SHADERPAINT_SIGNING_KEY")?;
    let password: String = std::env::var("SHADERPAINT_SIGNING_KEY_PASSWORD").unwrap_or_default();

    let installer: Vec<u8> =
        std::fs::read(&asked.installer).map_err(|error| format!("could not read {}: {error}", asked.installer))?;
    // The app refuses to run what it can't identify: fail here rather than publish it
    if !installer.starts_with(b"MZ") {
        return Err(format!("{} does not begin with MZ, so the app would refuse to run it", asked.installer));
    }

    let version: &str = shaderpaint_release::version_of(&asked.tag);
    let signature: String = shaderpaint_release::signature(&installer, &key, &password)?;
    let manifest = shaderpaint_release::manifest(version, &asked.notes, &asked.url, signature);
    let written: String = serde_json::to_string_pretty(&manifest).map_err(|error| format!("{error}"))? + "\n";
    std::fs::write(&asked.out, &written).map_err(|error| format!("could not write {}: {error}", asked.out))?;

    println!("signed {} ({} bytes) as {version}, and wrote {}", asked.installer, installer.len(), asked.out);
    Ok(())
}

#[derive(Debug)]
struct Asked {
    installer: String,
    tag: String,
    url: String,
    notes: String,
    out: String,
}

impl Asked {
    fn from(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut installer: Option<String> = None;
        let mut tag: Option<String> = None;
        let mut url: Option<String> = None;
        let mut notes: String = String::new();
        let mut notes_file: Option<String> = None;
        let mut out: String = "latest.json".to_string();
        let mut args = args.peekable();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{flag} wants a value after it"));
            match flag.as_str() {
                "--installer" => installer = Some(value()?),
                "--tag" => tag = Some(value()?),
                "--url" => url = Some(value()?),
                "--notes" => notes = value()?,
                "--notes-file" => notes_file = Some(value()?),
                "--out" => out = value()?,
                other => return Err(format!("{other} is not one of this tool's flags")),
            }
        }
        if notes_file.is_some() && !notes.is_empty() {
            return Err("--notes and --notes-file both given: pick one".to_string());
        }
        // A file: the notes are several lines from git, and a shell is where newlines get lost
        if let Some(path) = notes_file {
            notes = std::fs::read_to_string(&path)
                .map_err(|error| format!("could not read {path}: {error}"))?
                .trim()
                .to_string();
        }
        Ok(Self {
            installer: installer.ok_or("--installer is required")?,
            tag: tag.ok_or("--tag is required")?,
            url: url.ok_or("--url is required")?,
            notes,
            out,
        })
    }
}

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

#[cfg(test)]
mod tests {
    use super::Asked;

    fn asked(line: &[&str]) -> Result<Asked, String> {
        Asked::from(line.iter().map(|word| word.to_string()))
    }

    #[test]
    fn the_flags_are_read() {
        let asked: Asked = asked(&[
            "--installer",
            "setup.exe",
            "--tag",
            "v0.1.6",
            "--url",
            "https://example.invalid/setup.exe",
            "--notes",
            "what changed",
            "--out",
            "manifest.json",
        ])
        .expect("it parses");
        assert_eq!(asked.installer, "setup.exe");
        assert_eq!(asked.tag, "v0.1.6");
        assert_eq!(asked.notes, "what changed");
        assert_eq!(asked.out, "manifest.json");
    }

    #[test]
    fn a_missing_flag_is_refused() {
        let why: String = asked(&["--installer", "setup.exe"]).expect_err("it refuses");
        assert!(why.contains("--tag"), "{why}");
    }

    #[test]
    fn a_flag_with_nothing_after_it_is_refused() {
        let why: String = asked(&["--installer"]).expect_err("it refuses");
        assert!(why.contains("wants a value"), "{why}");
    }

    #[test]
    fn notes_can_come_from_a_file() {
        let path: std::path::PathBuf = std::env::temp_dir().join("shaderpaint-release-notes-test.txt");
        std::fs::write(&path, "- fixed the thing\n- fixed the other\n\n").expect("written");
        let asked: Asked = asked(&[
            "--installer",
            "setup.exe",
            "--tag",
            "v0.1.6",
            "--url",
            "https://example.invalid/setup.exe",
            "--notes-file",
            path.to_str().expect("a path"),
        ])
        .expect("it parses");
        assert_eq!(asked.notes, "- fixed the thing\n- fixed the other");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn notes_cannot_come_from_both() {
        let why: String = asked(&[
            "--installer",
            "setup.exe",
            "--tag",
            "v0.1.6",
            "--url",
            "https://example.invalid/setup.exe",
            "--notes",
            "one",
            "--notes-file",
            "other.txt",
        ])
        .expect_err("it refuses");
        assert!(why.contains("pick one"), "{why}");
    }

    /// A typo must not be read as a positional argument and ignored.
    #[test]
    fn an_unknown_flag_is_refused() {
        let why: String = asked(&["--instalr", "setup.exe"]).expect_err("it refuses");
        assert!(why.contains("not one of this tool's flags"), "{why}");
    }
}
