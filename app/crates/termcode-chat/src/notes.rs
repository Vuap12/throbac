//! Notes' text files: `notes/<id>.md` in the data folder (folder 0700, files 0600), the title
//! taken from the first line, and the check made before a note is saved into a project.
//! The index (who wrote it, where, when) is `sidebar::Note`, in notes.json.
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Titles are cut to this many chars.
const TITLE_MAX: usize = 80;

/// The notes folder in throbac's data folder (where workspaces.json is).
pub fn dir(data: &Path) -> PathBuf {
    data.join("notes")
}

/// Makes a new empty note file (and the folder) owner-only; its id.
pub fn create(dir: &Path) -> io::Result<String> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    for n in 0..100u32 {
        let id = format!("n{nanos:x}{n:02}");
        let mut o = fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        match o.open(dir.join(format!("{id}.md"))) {
            Ok(_) => return Ok(id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free note name"))
}

/// An id is safe as a file name: made by `create`, or at least nothing that could leave the
/// folder (notes.json can be edited by hand).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The first non-empty line without leading `#` marks, on one line, cut to TITLE_MAX chars;
/// empty for an empty note.
pub fn title(text: &str) -> String {
    let line = text.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("");
    if line.chars().count() <= TITLE_MAX { line.to_owned() } else { line.chars().take(TITLE_MAX - 1).collect::<String>() + "…" }
}

/// What in `text` looks like a key or token, said for a warning ("an AWS access key"); `None`
/// when nothing does.
pub fn secret(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN ") && text.contains("KEY-----") {
        return Some("a private key");
    }
    let tokens = text.split(|c: char| !(c.is_ascii_alphanumeric() || "+/_-".contains(c)));
    for t in tokens {
        let body = |prefix: &str| t.strip_prefix(prefix).map_or(0, str::len);
        if body("sk-") >= 16 {
            return Some("an API key (sk-…)");
        }
        if body("ghp_") >= 20 || body("gho_") >= 20 || body("github_pat_") >= 20 {
            return Some("a GitHub token");
        }
        if t.len() == 20 && t.starts_with("AKIA") && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
            return Some("an AWS access key");
        }
        if body("figd_") >= 20 {
            return Some("a Figma token");
        }
        if t.len() >= 32 && random_looking(t) {
            return Some("a long random-looking string");
        }
    }
    // A Discord bot token is three parts joined by dots: the bot's id, a time and a signature.
    let dotted = text.split(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)));
    for t in dotted {
        let parts: Vec<&str> = t.trim_matches('.').split('.').collect();
        if let [id, time, sign] = parts[..]
            && (23..=30).contains(&id.len())
            && (6..=7).contains(&time.len())
            && sign.len() >= 27
            && random_looking(id)
        {
            return Some("a Discord bot token");
        }
    }
    None
}

/// Upper case, lower case and digits, changing often: random text changes at more than half of
/// its characters, a path or a long name at far fewer (a lowercase hex hash has no upper case).
fn random_looking(t: &str) -> bool {
    let kind = |c: u8| [c.is_ascii_uppercase(), c.is_ascii_lowercase(), c.is_ascii_digit()].iter().position(|k| *k);
    let kinds: Vec<Option<usize>> = t.bytes().map(kind).collect();
    let changes = kinds.windows(2).filter(|w| w[0].is_some() && w[1].is_some() && w[0] != w[1]).count();
    (0..3).all(|k| kinds.contains(&Some(k))) && changes * 3 >= t.len()
}

/// A file that usually holds keys or passwords (`.env`, `id_rsa`, `*.pem`, `credentials.json`, …),
/// by its name or folder; its text is never read. Examples (`.env.example`) and public keys aren't.
pub fn secret_file(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    if [".example", ".sample", ".template", ".pub"].iter().any(|e| name.ends_with(e)) {
        return false;
    }
    let folder = path
        .parent()
        .is_some_and(|p| p.components().any(|c| [".ssh", ".aws", ".gnupg"].iter().any(|d| c.as_os_str().eq_ignore_ascii_case(d))));
    let stem = name.trim_start_matches('.').split('.').next().unwrap_or_default();
    folder
        || name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".env")
        || ["credentials", "credential", "secrets", "secret", "id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].contains(&stem)
        || [".netrc", "_netrc", ".npmrc", ".pypirc", ".pgpass", ".htpasswd", ".git-credentials"].contains(&name.as_str())
        || stem.starts_with("service-account")
        || [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".ppk", ".kdbx"].iter().any(|e| name.ends_with(e))
}

/// A web address with a key in it: a name and password before its host, a `token=…` or the like,
/// or anything `secret` spots.
pub fn secret_link(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let named = rest.split(['?', '&', '#', ';']).skip(1).filter_map(|p| p.split_once('=')).any(|(k, v)| {
        let k = k.to_lowercase();
        let words = ["token", "secret", "password", "passwd", "signature", "apikey", "api_key", "api-key", "access_key", "credential"];
        !v.is_empty() && (["key", "sig", "auth", "pwd"].contains(&k.as_str()) || words.iter().any(|w| k.contains(w)))
    });
    host.contains('@') || named || secret(url).is_some()
}

/// "Save to project…": writes `text` to `dest` (never over an existing file), then removes
/// `own`, throbac's copy (None: the note was already a project file, which stays). The note
/// is `dest` from then on.
pub fn to_project(text: &str, own: Option<&Path>, dest: &Path) -> io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(dest)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    match own.map(fs::remove_file) {
        Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn create_title_and_save_to_project() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/test-tmp/notes-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data);
        let d = dir(&data);
        let (a, b) = (create(&d).unwrap(), create(&d).unwrap());
        assert!(a != b && valid_id(&a));
        #[cfg(unix)]
        {
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&d), mode(&d.join(format!("{a}.md")))), (0o700, 0o600));
        }
        assert!(!valid_id("../x") && !valid_id("") && !valid_id("a/b"));

        let from = d.join(format!("{a}.md"));
        let proj = data.join("proj");
        fs::create_dir_all(&proj).unwrap();
        to_project("# Plan\n", Some(&from), &proj.join("plan.md")).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read_to_string(proj.join("plan.md")).unwrap(), "# Plan\n");
        to_project("# Plan\n", None, &proj.join("plan-2.md")).unwrap();
        assert!(proj.join("plan.md").exists(), "a project note saved again keeps its file");
        let e = to_project("x", Some(&d.join(format!("{b}.md"))), &proj.join("plan.md")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "never over an existing file");
        assert!(d.join(format!("{b}.md")).exists(), "and the note stays");
        let _ = fs::remove_dir_all(&data);

        assert_eq!(title("\n\n  ## Relay timeouts  \nbody"), "Relay timeouts");
        assert_eq!(title(" \n"), "");
        assert_eq!(title(&"x".repeat(100)).chars().count(), TITLE_MAX);
    }

    #[test]
    fn secrets_are_spotted() {
        assert_eq!(secret("key = sk-proj-abcdefghijklmnop1234"), Some("an API key (sk-…)"));
        assert_eq!(secret("export GH=ghp_abcdefghijklmnopqrstuvwx"), Some("a GitHub token"));
        assert_eq!(secret("AKIAIOSFODNN7EXAMPLE"), Some("an AWS access key"));
        assert_eq!(secret("-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blbn\n-----END OPENSSH PRIVATE KEY-----"), Some("a private key"));
        assert_eq!(secret("token: Xq9vT2mLp8RzW4kNc7HyB3dFg6JsA1eU"), Some("a long random-looking string"));
        // Made up, and put together here so no scanner takes this file for a leak.
        assert_eq!(secret(&format!("figma: figd_{}", "aB3dE6gH9".repeat(4))), Some("a Figma token"));
        let discord = format!("{}.{}.{}", "MTk4NjIyNDgzNDcxOTI1MjQ4", "Cl2FMQ", "ZnCjm1XVW7vRze4b7Cq4se7kKWs");
        assert_eq!(secret(&format!("bot = {discord}")), Some("a Discord bot token"));
        assert_eq!(secret("wJalrXUtnFEMI9K7MDENG2bPxRfiCY3xAmPlEkEy"), Some("a long random-looking string"));
        // Paths, addresses and long names aren't secrets.
        for plain in [
            "/srv/work/Projects/app2/src/components/ButtonGroup",
            "https://github.com/rust-lang/rust/blob/master/library/std/src/Path2.rs",
            "handleAnnotatorDiscardConfirmation2",
            "Screenshot-From-2026-12-29-at-Home-Folder",
            "https://docs.rs/iced/0.14.0/iced/widget/index.html",
        ] {
            assert_eq!(secret(plain), None, "{plain}");
        }
        // Ordinary notes: a commit hash, a path, a task list, an sk- word.
        assert_eq!(secret("fixed in 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39"), None);
        assert_eq!(secret("see src/relay/timeouts.rs and docs/FORMAT.md\n- [ ] sk-learn upgrade"), None);
    }

    #[test]
    fn secret_files_and_links() {
        for f in
            ["/p/.env", ".env.local", "prod.env", "/k/server.PEM", "tls.key", "/h/.ssh/config", "id_ed25519", "credentials.json", ".npmrc"]
        {
            assert!(secret_file(Path::new(f)), "{f}");
        }
        for f in [".env.example", "id_rsa.pub", "environment.md", "keyboard.rs", "docs/secretary.md", "monkey.png", "TODO.md"] {
            assert!(!secret_file(Path::new(f)), "{f}");
        }
        for u in ["https://x.io/a?access_token=abc", "https://me:pw@x.io/", "https://x.io/f?a=1&sig=9z", "https://x.io/cb#id_token=abc"] {
            assert!(secret_link(u), "{u}");
        }
        for u in ["https://docs.rs/bytes", "https://x.io/?q=token", "https://x.io/@someone/post", "https://x.io/?page=2&token="] {
            assert!(!secret_link(u), "{u}");
        }
    }
}
