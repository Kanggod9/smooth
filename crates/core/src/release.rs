//! New versions: what GitHub says about the newest one, and what is remembered from one run to the next.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// The only source of updates for this build, also reported by `--update-source`.
pub const REPO: &str = "Kanggod9/smooth";
pub fn latest_url() -> String {
    format!("https://api.github.com/repos/{REPO}/releases/latest")
}
/// The file of a release that is the program, for this processor. Older copies know the first name only.
pub const FILE: &str = if cfg!(target_arch = "aarch64") { "smooth-arm64.exe" } else { "smooth.exe" };
/// Nothing this program has a reason to be bigger than.
pub const LARGEST: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);
impl Version {
    /// `0.2.0`, also with a `v` in front. A beta has more after that and is not for everybody, so it is none.
    pub fn parse(s: &str) -> Option<Version> {
        let mut n = s.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u32>().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())));
        let v = Version(n.next()??, n.next()??, n.next()??);
        n.next().is_none().then_some(v)
    }
    /// The one that is running.
    pub fn own() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_default()
    }
}
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    Head(String),
    Item(String),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub notes: Vec<Note>,
    /// Where the program can be fetched.
    pub url: String,
    pub size: u64,
    /// SHA-256 in small hexadecimal letters.
    pub sum: String,
    pub page: String,
    /// Filled only after checking the publisher's signature.
    pub signature: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    NoCompatibleRelease,
    Rejected,
}

pub const SIGNATURE_SIZE: usize = 64;

/// This exact UTF-8 message is also constructed by .github/Sign-Release.ps1.
/// The signature covers the repository, processor, version, length and every byte of the executable.
pub fn message(version: Version, size: u64, sum: &str) -> String {
    format!("Smooth update v1\n{REPO}\n{FILE}\n{version}\n{size}\n{sum}\n")
}

/// Parse untrusted metadata. The caller must verify the detached signature before making an offer.
pub fn read(json: &str) -> Result<Release, Problem> {
    use Problem::*;
    let v: Value = serde_json::from_str(json).map_err(|_| Rejected)?;
    if ["draft", "prerelease"].iter().any(|k| v.get(k).and_then(Value::as_bool) != Some(false)) {
        return Err(Rejected);
    }
    let tag = v["tag_name"].as_str().ok_or(Rejected)?;
    let number = tag.strip_prefix("fork-v").or_else(|| tag.strip_prefix('v')).unwrap_or(tag);
    let version = Version::parse(number).filter(|v| v.to_string() == number).ok_or(Rejected)?;
    let base = format!("https://github.com/{REPO}/releases");
    let page = format!("{base}/tag/{tag}");
    let url = format!("{base}/download/{tag}/{FILE}");
    if v["html_url"].as_str() != Some(&page) {
        return Err(Rejected);
    }
    let assets = v["assets"].as_array().ok_or(Rejected)?;
    if assets.iter().any(|a| a["name"].as_str().is_none()) {
        return Err(Rejected);
    }
    let one = |name: &str, missing: Problem| {
        let mut matching = assets.iter().filter(|a| a["name"].as_str() == Some(name));
        let asset = matching.next().ok_or(missing)?;
        if matching.next().is_some() {
            return Err(Rejected);
        }
        Ok(asset)
    };
    let file = one(FILE, NoCompatibleRelease)?;
    let sig = one(&format!("{FILE}.sig"), Rejected)?;
    let size = file["size"].as_u64().filter(|s| (1..=LARGEST).contains(s)).ok_or(Rejected)?;
    let digest = file["digest"].as_str().ok_or(Rejected)?.to_ascii_lowercase();
    let sum = digest.strip_prefix("sha256:").filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).ok_or(Rejected)?;
    if file["browser_download_url"].as_str() != Some(&url) || sig["browser_download_url"] != format!("{url}.sig") || sig["size"].as_u64() != Some(SIGNATURE_SIZE as u64) {
        return Err(Rejected);
    }
    Ok(Release { version, notes: notes(v["body"].as_str().unwrap_or_default()), url, size, sum: sum.into(), page, signature: vec![] })
}
/// The Markdown of a release as plain lines.
fn notes(md: &str) -> Vec<Note> {
    let mut v: Vec<Note> = vec![];
    // Whether the next line still belongs to the last one.
    let mut on = false;
    for l in md.lines().map(str::trim) {
        if l.is_empty() || l.starts_with("<!--") {
            on = false;
        } else if l.starts_with('#') {
            v.push(Note::Head(plain(l.trim_start_matches('#'))));
            on = false;
        } else if let Some(t) = l.strip_prefix("- ").or(l.strip_prefix("* ")) {
            v.push(Note::Item(plain(t)));
            on = true;
        } else if let (true, Some(Note::Item(t) | Note::Text(t))) = (on, v.last_mut()) {
            *t = format!("{t} {}", plain(l));
        } else {
            v.push(Note::Text(plain(l)));
            on = true;
        }
    }
    v.retain(|n| !matches!(n, Note::Head(t) | Note::Item(t) | Note::Text(t) if t.is_empty()));
    v.truncate(60);
    v
}
/// Without the signs that make words bold, and with links reduced to their words.
fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('[') {
        let Some(b) = rest[a + 1..].find("](").map(|b| a + 1 + b) else { break };
        if let Some(inner) = rest[a + 1..b].rfind('[') {
            out += &rest[..a + 1 + inner];
            rest = &rest[a + 1 + inner..];
            continue;
        }
        let Some(c) = rest[b + 2..].find(')').map(|c| b + 2 + c) else { break };
        out += &rest[..a];
        out += &rest[a + 1..b];
        rest = &rest[c + 1..];
    }
    out += rest;
    out.replace("**", "").replace('`', "").trim().chars().take(400).collect()
}

/// Kept in `update.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// Notices from another repository must not suppress this fork's updates.
    pub repo: String,
    /// The version that ran last.
    pub ran: String,
    /// The newest one the user was told about.
    pub told: String,
    /// One that did not start and was taken back.
    pub failed: String,
}
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    Updated,
    Failed(String),
}
impl Memory {
    /// Called once at every start: is there something to say about the version now running?
    pub fn begin(&mut self, own: Version) -> Option<News> {
        if self.repo != REPO {
            self.repo = REPO.into();
            self.told.clear();
            self.failed.clear();
        }
        let was = Version::parse(&std::mem::replace(&mut self.ran, own.to_string()));
        match std::mem::take(&mut self.failed) {
            f if !f.is_empty() => Some(News::Failed(f)),
            _ => was.filter(|w| *w < own).map(|_| News::Updated),
        }
    }
    /// Whether this version is still news. It is only once.
    pub fn tell(&mut self, v: Version) -> bool {
        let new = Version::parse(&self.told).is_none_or(|t| t < v);
        if new {
            self.told = v.to_string();
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(change: impl Fn(&mut Value)) -> Result<Release, Problem> {
        let mut v = serde_json::json!({
            "tag_name": "v0.3.0", "draft": false, "prerelease": false, "html_url": "https://github.com/Kanggod9/smooth/releases/tag/v0.3.0",
            "body": "## New\r\n\r\n- **Updates** from the [program](https://x.y/z) itself,\r\n  with `notes`\r\n* Second\r\n\r\nThanks!\r\n",
            "assets": [{
                "name": FILE, "size": 3000000, "digest": "sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
                "url": "https://api.github.com/repos/Kanggod9/smooth/releases/assets/1",
                "browser_download_url": format!("https://github.com/Kanggod9/smooth/releases/download/v0.3.0/{FILE}"),
            }, {
                "name": format!("{FILE}.sig"), "size": SIGNATURE_SIZE,
                "browser_download_url": format!("https://github.com/Kanggod9/smooth/releases/download/v0.3.0/{FILE}.sig"),
            }],
        });
        change(&mut v);
        read(&v.to_string())
    }
    fn answer(change: impl Fn(&mut Value)) -> Option<Release> {
        inspect(change).ok()
    }

    /// The program for the other kind of processor.
    const OTHER: &str = if cfg!(target_arch = "aarch64") { "smooth.exe" } else { "smooth-arm64.exe" };

    #[test]
    fn versions() {
        let v = |s| Version::parse(s);
        assert_eq!(v("v0.2.10"), Some(Version(0, 2, 10)));
        assert!(v("0.2.10") > v("0.2.9") && v("1.0.0") > v("0.99.99"));
        for bad in ["", "v", "1.2", "1.2.3.4", "0.3.0-beta", "1.+2.3", "1.2.99999999999"] {
            assert_eq!(v(bad), None, "{bad}");
        }
        assert_eq!(Version::own().to_string(), env!("CARGO_PKG_VERSION"));
    }
    #[test]
    fn a_release() {
        let r = answer(|_| {}).unwrap();
        assert_eq!((r.version, r.size), (Version(0, 3, 0), 3_000_000));
        assert!(r.sum.starts_with("ba7816bf"));
        assert_eq!(r.notes, [Note::Head("New".into()), Note::Item("Updates from the program itself, with notes".into()), Note::Item("Second".into()), Note::Text("Thanks!".into())]);
    }
    #[test]
    fn each_processor_gets_its_own_file() {
        let r = answer(|v| {
            let mut other = v["assets"][0].clone();
            (other["name"], other["size"]) = (OTHER.into(), 1.into());
            v["assets"].as_array_mut().unwrap().insert(0, other);
        });
        assert_eq!(r.unwrap().size, 3_000_000);
    }
    /// Whatever cannot be checked, or comes from somewhere else, is not offered.
    #[test]
    fn not_a_release() {
        assert_eq!(answer(|v| v["prerelease"] = true.into()), None);
        assert_eq!(answer(|v| v["assets"][0]["name"] = OTHER.into()), None);
        assert_eq!(answer(|v| v["assets"][0]["digest"] = Value::Null), None);
        assert_eq!(answer(|v| v["assets"][0]["digest"] = "sha256:12".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["size"] = (1u64 << 40).into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = format!("https://github.com/Kanggod9/smooth-shell/releases/download/v0.3.0/{FILE}").into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = format!("http://github.com/Kanggod9/smooth/releases/download/v0.3.0/{FILE}").into()), None);
        assert_eq!(read(r#"{"message": "Not Found"}"#), Err(Problem::Rejected));
    }
    #[test]
    fn missing_architecture_is_distinct_from_invalid_metadata_and_missing_signatures() {
        use Problem::*;
        assert_eq!(inspect(|v| v["assets"] = serde_json::json!([])), Err(NoCompatibleRelease));
        assert_eq!(inspect(|v| v["assets"] = Value::Null), Err(Rejected));
        assert_eq!(inspect(|v| v["draft"] = "false".into()), Err(Rejected));
        assert_eq!(inspect(|v| v["assets"][1]["name"] = "unsigned".into()), Err(Rejected));
        assert_eq!(inspect(|v| v["assets"][1]["size"] = 63.into()), Err(Rejected));
        assert_eq!(inspect(|v| v["assets"][1]["browser_download_url"] = "https://example.org/smooth.exe.sig".into()), Err(Rejected));
        for i in 0..=1 {
            assert_eq!(
                inspect(|v| {
                    let duplicate = v["assets"][i].clone();
                    v["assets"].as_array_mut().unwrap().push(duplicate);
                }),
                Err(Rejected)
            );
        }
    }
    #[test]
    fn signing_format_is_exact_and_architecture_specific() {
        assert_eq!(message(Version(1, 2, 3), 99, "abcdef"), format!("Smooth update v1\nKanggod9/smooth\n{FILE}\n1.2.3\n99\nabcdef\n"));
    }
    #[test]
    fn update_checks_and_downloads_stay_in_the_fork() {
        assert_eq!(latest_url(), "https://api.github.com/repos/Kanggod9/smooth/releases/latest");
        let from = |page: &str, asset: &str, tag: &str, file: &str| {
            answer(|v| {
                v["tag_name"] = tag.into();
                v["html_url"] = format!("https://github.com/{page}/releases/tag/{tag}").into();
                v["assets"][0]["browser_download_url"] = format!("https://github.com/{asset}/releases/download/{tag}/{file}").into();
                v["assets"][1]["browser_download_url"] = format!("https://github.com/{asset}/releases/download/{tag}/{file}.sig").into();
            })
        };
        for tag in ["fork-v0.7.0", "v0.7.0", "0.7.0"] {
            let r = from(REPO, REPO, tag, FILE).unwrap();
            assert_eq!(r.version, Version(0, 7, 0));
            assert_eq!(from(REPO, REPO, tag, OTHER), None);
            for (page, asset) in [("fursonek/smooth", REPO), (REPO, "fursonek/smooth"), ("fursonek/smooth", "fursonek/smooth")] {
                assert_eq!(from(page, asset, tag, FILE), None);
            }
        }
        for tag in ["fork-v0.7.0-beta", "fork-vv0.7.0", "fork-v0.7.0/../v0.8.0", " v0.7.0"] {
            assert_eq!(from(REPO, REPO, tag, FILE), None);
        }
        assert_eq!(answer(|v| v["tag_name"] = "fork-v0.3.0".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = format!("https://github.com/{REPO}/releases/download/v0.4.0/{FILE}").into()), None);
        assert_eq!(answer(|v| v["draft"] = true.into()), None);
    }
    #[test]
    fn switching_repositories_keeps_the_installed_version_and_resets_notices_once() {
        let mut m: Memory = serde_json::from_str(r#"{"ran":"0.7.0","told":"1.0.0","failed":"0.9.0"}"#).unwrap();
        assert_eq!(m.begin(Version(0, 7, 0)), None);
        assert_eq!(m.repo, REPO);
        assert!(m.tell(Version(0, 7, 1)));
        assert_eq!(m.begin(Version(0, 7, 0)), None);
        assert!(!m.tell(Version(0, 7, 1)));
    }
    #[test]
    fn told_once() {
        let mut m = Memory::default();
        assert!(m.tell(Version(0, 3, 0)) && !m.tell(Version(0, 3, 0)) && !m.tell(Version(0, 2, 9)) && m.tell(Version(0, 3, 1)));
    }
    #[test]
    fn after_an_update() {
        let mut m = Memory::default();
        // The very first start is no update.
        assert_eq!(m.begin(Version(0, 2, 0)), None);
        assert_eq!(m.begin(Version(0, 3, 0)), Some(News::Updated));
        assert_eq!(m.begin(Version(0, 3, 0)), None);
        // Back to an old one by hand.
        assert_eq!(m.begin(Version(0, 2, 0)), None);
        m.failed = "0.3.1".into();
        assert_eq!(m.begin(Version(0, 2, 0)), Some(News::Failed("0.3.1".into())));
        assert_eq!(m.begin(Version(0, 2, 0)), None);
    }
    #[test]
    fn bracketed_text_before_a_link_is_kept() {
        assert_eq!(plain("[fix] see [notes](https://example.com)"), "[fix] see notes");
        assert_eq!(plain("[unclosed [link](https://example.com)"), "[unclosed link");
        assert_eq!(plain("[](https://example.com)"), "");
    }
}
