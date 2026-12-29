//! Private copies of remote calendars. File access is serialized on workers, never across a fetch.
use smooth_core::{feeds, ics, store};
use smooth_platform::{util, vault};
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const LARGEST: usize = 32 << 20;
static FILES: Mutex<()> = Mutex::new(());

fn old_name(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    format!("{hash:016x}.ics")
}

fn filename(url: &str) -> io::Result<String> {
    let hash = util::sha256(url.as_bytes());
    if hash.len() != 64 {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(format!("smooth-{hash}.cache"))
}

fn belongs(name: &str) -> bool {
    name.strip_prefix("smooth-").and_then(|s| s.strip_suffix(".cache")).is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Run at startup, on refresh and after removing even the last subscription. Check the generation
/// under the same lock as save so a late network reply cannot bring a removed calendar back.
pub fn prepare(dir: &Path, urls: &[String], current: impl Fn() -> bool) -> io::Result<()> {
    let _lock = FILES.lock().unwrap();
    if !current() || !dir.try_exists()? {
        return Ok(());
    }
    if !vault::ordinary(dir, true) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let remote = urls.iter().filter_map(|u| feeds::calendar(u)).collect::<Vec<_>>();
    let wanted = remote.iter().map(|url| filename(url)).collect::<io::Result<Vec<_>>>()?;
    let local = urls.iter().filter(|u| feeds::calendar(u).is_none()).filter_map(|u| fs::canonicalize(u).ok()).collect::<Vec<_>>();
    store::tidy(dir);
    let mut result = Ok(());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !vault::ordinary(&path, false) || wanted.contains(&name) || (!local.is_empty() && fs::canonicalize(&path).is_ok_and(|p| local.contains(&p))) {
            continue;
        }
        if name.strip_suffix(".ics").is_some_and(|stem| stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit())) {
            // Old builds used a sixteen-digit hash. Migrate valid offline data before going online.
            let Some(text) = ics::read_file(&path, LARGEST).filter(|t| ics::whole(t)) else { continue };
            if let Some(i) = remote.iter().position(|url| old_name(url) == name) {
                let new = dir.join(&wanted[i]);
                if !new.exists() {
                    result = result.and(write(&new, &text));
                }
            }
        } else if !belongs(&name) {
            continue;
        }
        // Cached copies are disposable. Even if protection failed, retire the old plaintext.
        result = result.and(fs::remove_file(path));
    }
    result
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    store::write_atomic(path, &vault::seal(text.as_bytes().to_owned())?)
}
pub fn save(dir: &Path, url: &str, text: &str, current: impl Fn() -> bool) -> io::Result<()> {
    let _lock = FILES.lock().unwrap();
    if !current() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    if !vault::ordinary(dir, true) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    write(&dir.join(filename(url)?), text)
}

pub fn read(dir: &Path, url: &str) -> Option<String> {
    let path: PathBuf = dir.join(filename(url).ok()?);
    if !vault::ordinary(dir, true) || !vault::ordinary(&path, false) {
        return None;
    }
    let mut data = Vec::new();
    let limit = LARGEST + 65536;
    fs::File::open(path).ok()?.take(limit as u64 + 1).read_to_end(&mut data).ok()?;
    if data.len() > limit || !vault::sealed(&data) {
        return None;
    }
    let text = String::from_utf8(vault::unseal(data).ok()?).ok()?;
    (text.len() <= LARGEST && ics::whole(&text)).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_offline_remove_last_and_ignore_a_late_fetch() {
        let dir = std::env::temp_dir().join(format!("smooth-calendar-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (a, b) = ("https://example.org/a/private.ics", "https://example.org/b/private.ics");
        let text = "BEGIN:VCALENDAR\r\nSUMMARY:private event\r\nEND:VCALENDAR\r\n";
        let local = dir.join("family.ics");
        let old = dir.join(old_name(a));
        let unrelated = dir.join("unrelated.cache");
        for p in [&local, &old, &unrelated, &dir.join(old_name(b))] {
            fs::write(p, text).unwrap();
        }
        let path = |u| dir.join(filename(u).unwrap());
        prepare(&dir, &[a.into(), local.to_string_lossy().into_owned()], || true).unwrap();
        assert!(!old.exists() && !dir.join(old_name(b)).exists());
        assert_eq!(read(&dir, a).as_deref(), Some(text));
        let raw = fs::read(path(a)).unwrap();
        assert!(vault::sealed(&raw) && !raw.windows(7).any(|s| s == b"private"));
        save(&dir, b, text, || true).unwrap();
        prepare(&dir, &[b.into()], || true).unwrap();
        assert!(!path(a).exists() && path(b).exists());
        prepare(&dir, &[], || false).unwrap();
        assert!(path(b).exists());
        prepare(&dir, &[], || true).unwrap();
        save(&dir, a, text, || false).unwrap();
        assert!(!path(a).exists() && !path(b).exists());
        assert!(local.exists() && unrelated.exists());
        fs::write(path(a), text).unwrap();
        assert!(read(&dir, a).is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
