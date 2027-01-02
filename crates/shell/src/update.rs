//! Updating. The new version is fetched, checked and tried before anything is replaced. The old file
//! stays next to it, and that old program watches over the first seconds of the new one: if it does not
//! start, everything goes back to how it was.
use crate::jobs::{Link, Msg};
use crate::{guard, win};
use smooth_core::i18n::tr;
use smooth_core::release::{self, Memory, Problem, Release, Version, LARGEST, REPO, SIGNATURE_SIZE};
use smooth_core::store;
use smooth_platform::util::{hex, sha256, thread, unhex};
use smooth_platform::{publisher, web};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
use windows::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};

/// What came of looking for a new version.
pub enum Answer {
    Newest(Release),
    /// There is no release, or none this program could use.
    Unavailable,
    Rejected,
    Silence,
}
impl Answer {
    pub fn error(&self) -> &'static str {
        match self {
            Self::Unavailable => tr("No compatible release"),
            Self::Rejected => tr("Release verification failed"),
            Self::Silence => tr("GitHub does not answer"),
            Self::Newest(_) => "",
        }
    }
}

/// What is remembered between two runs.
pub fn memory_file() -> PathBuf {
    crate::app::file("update.json")
}
fn exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}
/// The files next to the program that updating needs: the one to come and the one before.
fn new(exe: &Path) -> PathBuf {
    exe.with_extension("new.exe")
}
fn old(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}
/// Once nobody needs them any more.
pub fn clean() {
    clean_beside(&exe());
}
pub fn clean_beside(exe: &Path) {
    for f in [new(exe), old(exe)] {
        let _ = std::fs::remove_file(f);
    }
}

pub fn look(link: &Link) {
    let link = link.clone();
    thread("update", move || link.send(Msg::Release(check())));
}

pub fn check() -> Answer {
    match web::get(&release::latest_url()) {
        Ok(t) => inspect(&t, |url| web::fetch(url, SIGNATURE_SIZE, |_| {}).ok()),
        Err(e) if web::missing(&e) => Answer::Unavailable,
        Err(_) => Answer::Silence,
    }
}
fn inspect(json: &str, signature: impl FnOnce(&str) -> Option<Vec<u8>>) -> Answer {
    let mut r = match release::read(json) {
        Ok(r) => r,
        Err(Problem::NoCompatibleRelease) => return Answer::Unavailable,
        Err(Problem::Rejected) => return Answer::Rejected,
    };
    let Some(sig) = signature(&format!("{}.sig", r.url)) else { return Answer::Rejected };
    if !publisher::verifies(r.version, r.size, &r.sum, &sig) {
        return Answer::Rejected;
    }
    if r.version < Version::own() {
        return Answer::Unavailable;
    }
    r.signature = sig;
    Answer::Newest(r)
}

/// Fetch it and put it in place. When that has worked, this program only has to end.
pub fn fetch(link: &Link, r: Release, trial: bool) {
    let link = link.clone();
    thread("update", move || {
        let done = bytes(&link, &r).and_then(|b| replace(&exe(), &b, &r, trial));
        link.send(Msg::Updated(done));
    });
}
fn bytes(link: &Link, r: &Release) -> Result<Vec<u8>, String> {
    let mut told = 0;
    let part = |n: usize| {
        let p = (n as u64 * 100 / r.size.max(1)).min(100);
        if p >= told + 2 {
            told = p;
            link.send(Msg::Fetched(p as f32 / 100.0));
        }
    };
    web::fetch(&r.url, r.size.min(LARGEST) as usize, part).map_err(|e| e.message())
}

/// Hold the verified file against replacement and writing through the first launch.
fn verified_file(path: &Path, version: Version, signature: &[u8]) -> Option<File> {
    let f = File::options().read(true).share_mode(FILE_SHARE_READ.0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 || !(1..=LARGEST).contains(&meta.len()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&f).take(LARGEST + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == meta.len() && publisher::verifies(version, meta.len(), &sha256(&bytes), signature)).then_some(f)
}

/// Offline verification of a release and its adjacent .sig without executing the candidate.
pub fn verify_local(path: &Path, number: &str) -> bool {
    let Some(v) = Version::parse(number).filter(|v| v.to_string() == number) else { return false };
    if path.file_name().is_none_or(|name| name != release::FILE) {
        return false;
    }
    let path_sig = path.with_file_name(format!("{}.sig", release::FILE));
    let mut sig = vec![];
    File::open(path_sig).and_then(|f| f.take(SIGNATURE_SIZE as u64 + 1).read_to_end(&mut sig)).is_ok() && verified_file(path, v, &sig).is_some()
}

fn replace(exe: &Path, bytes: &[u8], r: &Release, trial: bool) -> Result<(), String> {
    if r.version <= Version::own() || bytes.len() as u64 != r.size || sha256(bytes) != r.sum || !publisher::verifies(r.version, r.size, &r.sum, &r.signature) {
        return Err(tr("Release verification failed").into());
    }
    let (new, old) = (new(exe), old(exe));
    let cannot_write = |e: std::io::Error| format!("{} {e}", tr("Smooth cannot change its own file:"));
    let mut f = File::options().create_new(true).write(true).share_mode(0).open(&new).map_err(cannot_write)?;
    let result = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&new);
        return Err(cannot_write(e));
    }
    // Recheck the actual file before even --version. Keep the same handle for both probes.
    let Some(held) = verified_file(&new, r.version, &r.signature) else {
        let _ = std::fs::remove_file(&new);
        return Err(tr("Release verification failed").into());
    };
    let ok = says(&new, "--version").as_deref() == Some(&format!("{} {}", smooth_core::APP, r.version));
    if !ok || says(&new, "--update-source").as_deref() != Some(REPO) {
        drop(held);
        let _ = std::fs::remove_file(&new);
        return Err(if ok { tr("What arrived is not what was published") } else { tr("The new version does not start on this computer") }.into());
    }
    make_room(&old, Duration::from_secs(30));
    drop(held);
    // Windows lets a program that is running be renamed, but not overwritten.
    let swapped = std::fs::rename(exe, &old).and_then(|_| std::fs::rename(&new, exe).inspect_err(|_| drop(std::fs::rename(&old, exe))));
    swapped.map_err(|e| format!("{} {e}", tr("Smooth cannot change its own file:")))?;
    let mut c = Command::new(&old);
    c.args(["--handover", &std::process::id().to_string(), &r.version.to_string(), &hex(&r.signature)]).args(trial.then_some("--try"));
    c.creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn().map(drop).map_err(|e| {
        let _ = std::fs::rename(exe, &new);
        let _ = std::fs::rename(&old, exe);
        e.to_string()
    })
}
/// Right after an update the program before it still watches over this one, and Windows keeps the file of whatever is running.
fn make_room(old: &Path, time: Duration) {
    let since = Instant::now();
    while std::fs::remove_file(old).is_err() && old.exists() && since.elapsed() < time {
        std::thread::sleep(Duration::from_millis(200));
    }
}
/// What a program answers to a build query, if it does so within a moment.
fn says(exe: &Path, option: &str) -> Option<String> {
    let mut p = Command::new(exe).arg(option).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW.0).spawn().ok()?;
    // Whoever looks for viruses wants to see a new program first, and may take a while.
    let end = wait(&mut p, Duration::from_secs(20));
    if end.is_none() {
        let _ = p.kill();
    }
    let out = p.wait_with_output().ok()?;
    end.filter(|ok| *ok).map(|_| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
/// `Some(true)`: it has ended well. `None`: it is still running after that time.
fn wait(p: &mut Child, time: Duration) -> Option<bool> {
    let since = Instant::now();
    loop {
        if let Ok(Some(s)) = p.try_wait() {
            return Some(s.success());
        }
        if since.elapsed() > time {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The old program, started under its new name: wait for the running copy to end, start the new one,
/// and take its place again if it ends badly or never gets anywhere.
pub fn hand_over(pid: u32, version: &str, args: &[String]) {
    let me = exe();
    // smooth.old.exe → smooth.exe
    let exe = me.with_extension("").with_extension("exe");
    let Some(v) = Version::parse(version).filter(|v| *v > Version::own() && v.to_string() == version) else { return };
    let Some((hex, args)) = args.split_first() else { return };
    let Some(sig) = unhex(hex).filter(|s| s.len() == SIGNATURE_SIZE) else { return };
    if old(&exe) != me || pid == 0 || !(args.is_empty() || args == ["--try"]) {
        return;
    }
    if !guard::ended(pid, Duration::from_secs(20)) {
        let parent = smooth_platform::util::ancestry(std::process::id());
        let image = smooth_platform::util::process_path(pid).map(PathBuf::from);
        if parent.get(1) != Some(&pid) || !image.is_some_and(|p| p == exe || p == me) {
            return;
        }
        smooth_platform::wins::end(pid);
        guard::ended(pid, Duration::from_secs(5));
    }
    let start = || Command::new(&exe).args(args).creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn();
    // The staged file had to be unlocked for the rename. Verify it again at its final path.
    let child = verified_file(&exe, v, &sig).and_then(|_lock| start().ok());
    let ok = child.is_some_and(|mut p| match wait(&mut p, Duration::from_secs(20)) {
        // Somebody may have closed it already.
        Some(ok) => ok,
        None if win::there() => true,
        None => {
            let _ = p.kill();
            let _ = p.wait();
            false
        }
    });
    if ok {
        return;
    }
    // Its guard may still be busy with the taskbar, so the file can be renamed but not deleted.
    let _ = std::fs::remove_file(new(&exe));
    if std::fs::rename(&exe, new(&exe)).and_then(|_| std::fs::rename(&me, &exe).inspect_err(|_| drop(std::fs::rename(new(&exe), &exe)))).is_ok() {
        let mut m: Memory = store::load(&memory_file());
        m.failed = version.into();
        let _ = store::save(&memory_file(), &m);
        let _ = start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_failed_check_never_claims_to_be_current_or_keeps_an_old_offer() {
        use crate::state::{Stage, Update};
        let mut u = Update::default();
        let mut r = Release { version: Version::own(), notes: vec![], url: String::new(), size: 1, sum: "0".repeat(64), page: String::new(), signature: vec![0; SIGNATURE_SIZE] };
        assert!(!u.current());
        assert!(u.begin_check(false));
        assert!(!u.begin_check(true));
        assert_eq!(u.stage, Stage::Looking { manual: true });
        u.checked(Answer::Newest(r.clone()), 123);
        assert!(u.current());
        r.version = Version(99, 0, 0);
        for answer in [Answer::Unavailable, Answer::Rejected, Answer::Silence] {
            u.checked(Answer::Newest(r.clone()), 124);
            assert!(u.newer().is_some() && !u.current());
            let error = answer.error().to_string();
            u.checked(answer, 125);
            assert_eq!(u.stage, Stage::Failed(error));
            assert!(!u.current() && u.newer().is_none() && u.release.is_none() && u.looked.is_none());
        }
        assert_ne!(Answer::Unavailable.error(), Answer::Rejected.error());
        u.stage = Stage::Fetching(0.5);
        assert!(!u.begin_check(true));
    }
    #[test]
    fn release_metadata_alone_cannot_authorize_a_program() {
        let file = release::FILE;
        let base = format!("https://github.com/{REPO}/releases");
        let url = format!("{base}/download/fork-v9.9.9/{file}");
        let data = serde_json::json!({
            "draft":false, "prerelease":false, "tag_name":"fork-v9.9.9", "html_url":format!("{base}/tag/fork-v9.9.9"),
            "assets":[{"name":file,"size":3,"digest":format!("sha256:{}",sha256(b"abc")),"browser_download_url":url},
                {"name":format!("{file}.sig"),"size":64,"browser_download_url":format!("{url}.sig")}]
        })
        .to_string();
        assert!(matches!(
            inspect(&data, |u| {
                assert_eq!(u, format!("{url}.sig"));
                Some(vec![0; SIGNATURE_SIZE])
            }),
            Answer::Rejected
        ));
        assert!(matches!(inspect(&data, |_| None), Answer::Rejected));
        assert!(matches!(inspect("{}", |_| panic!("no fetch")), Answer::Rejected));
    }
    #[test]
    fn names_of_the_files() {
        let exe = Path::new(r"C:\Some.folder\smooth.exe");
        assert_eq!(new(exe), Path::new(r"C:\Some.folder\smooth.new.exe"));
        assert_eq!(old(exe).with_extension("").with_extension("exe"), exe);
    }
    /// Two updates in a row: the second one waits for the watch of the first to end.
    #[test]
    fn waits_for_a_file_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let old = std::env::temp_dir().join(format!("smooth-room-{}.exe", std::process::id()));
        std::fs::write(&old, "the one before").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
        make_room(&old, Duration::from_millis(100));
        assert!(old.exists());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        make_room(&old, Duration::from_secs(20));
        assert!(!old.exists());
        t.join().unwrap();
    }
    /// Something that is not the program must leave the running one alone.
    #[test]
    fn a_wrong_file_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("smooth-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::write(&exe, "the old one").unwrap();
        let r = Release { version: release::Version(9, 9, 9), notes: vec![], url: String::new(), size: 13, sum: sha256(b"not a program"), page: String::new(), signature: vec![0; SIGNATURE_SIZE] };
        assert!(replace(&exe, b"not a program", &r, false).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
