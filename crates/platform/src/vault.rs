//! Protect private data with the Windows user's key, including in a custom data directory.
use crate::util::data_dir;
use smooth_core::stash::picture_id;
use std::fs;
use std::io::{Error, ErrorKind, Result, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, SystemTime};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::*;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const MARK: &[u8] = b"Smooth sealed 1\n";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

pub fn sealed(bytes: &[u8]) -> bool {
    bytes.starts_with(MARK)
}
pub fn seal(plain: Vec<u8>) -> Result<Vec<u8>> {
    protect(&plain, |b| crypt(b, true))
}
fn protect(plain: &[u8], encrypt: impl FnOnce(&[u8]) -> Option<Vec<u8>>) -> Result<Vec<u8>> {
    let cipher = encrypt(plain).filter(|c| !c.is_empty()).ok_or(ErrorKind::PermissionDenied)?;
    Ok([MARK, &cipher].concat())
}
/// Accept legacy plaintext on read. An unavailable key is never a reason to overwrite the file.
pub fn unseal(b: Vec<u8>) -> Result<Vec<u8>> {
    match b.strip_prefix(MARK) {
        Some(s) => crypt(s, false).ok_or(Error::from(ErrorKind::PermissionDenied)),
        None => Ok(b),
    }
}
fn crypt(b: &[u8], seal: bool) -> Option<Vec<u8>> {
    unsafe {
        let from = CRYPT_INTEGER_BLOB { cbData: b.len().try_into().ok()?, pbData: b.as_ptr() as _ };
        let mut to = CRYPT_INTEGER_BLOB::default();
        if seal { CryptProtectData(&from, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut to) } else { CryptUnprotectData(&from, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut to) }
            .ok()?;
        let out = std::slice::from_raw_parts(to.pbData, to.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(to.pbData as _)));
        Some(out)
    }
}

pub fn read(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    unseal(std::fs::read(path)?)
}
/// Skip links and Windows junctions, including ones pointing at other people's folders.
pub fn ordinary(path: &Path, directory: bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 && if directory { m.is_dir() } else { m.is_file() })
}

pub fn picture(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else { return false };
    let Some(stem) = relative.file_stem().and_then(|n| n.to_str()) else { return false };
    if path.extension().is_none_or(|e| e != "png") || !ordinary(root, true) {
        return false;
    }
    // Before 0.4 a picture was just <id>.png. New names end in the date and time it was saved.
    match relative.components().count() {
        1 => picture_id(stem),
        2 => {
            let Some(folder) = relative.parent() else { return false };
            folder.to_str().is_some_and(picture_id) && ordinary(&root.join(folder), true) && stamped(stem)
        }
        _ => false,
    }
}
fn stamped(stem: &str) -> bool {
    let mut parts = stem.rsplitn(3, ' ');
    let (Some(time), Some(date), Some(what)) = (parts.next(), parts.next(), parts.next()) else { return false };
    !what.is_empty() && !what.contains(':') && time.len() == 6 && time.bytes().all(|b| b.is_ascii_digit()) && date.len() == 10 && smooth_core::date::Date::parse(date).is_some()
}
pub fn ours(path: &str) -> bool {
    let path = Path::new(path);
    picture(&data_dir().join("stash"), path) && ordinary(path, false)
}

/// Check the header only for already protected images. Older builds left plain PNGs after sharing.
pub fn protect_picture(path: &Path) -> Result<()> {
    use std::io::Read;
    let mut header = [0; 8];
    fs::File::open(path)?.read_exact(&mut header)?;
    if header == PNG {
        let b = fs::read(path)?;
        if b.starts_with(PNG) {
            replace_existing(path, &seal(b)?)?;
        }
    }
    Ok(())
}

/// A deletion on the UI thread wins over a conversion that is still in progress.
fn replace_existing(path: &Path, bytes: &[u8]) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{ReplaceFileW, REPLACE_FILE_FLAGS};
    smooth_core::store::write_atomic_with(path, bytes, |tmp, dest| unsafe {
        ReplaceFileW(&HSTRING::from(dest.as_os_str()), &HSTRING::from(tmp.as_os_str()), None, REPLACE_FILE_FLAGS(0), None, None).map_err(Error::other)
    })
}

const EXPIRE: Duration = Duration::from_secs(10 * 60);
static SWEEP: AtomicBool = AtomicBool::new(true);

fn shared() -> PathBuf {
    std::env::temp_dir().join("Smooth-shared-images")
}

/// Other applications need a regular file for opening, editing and dragging. Give them a short-lived
/// copy with a unique name. Never write the decrypted contents back over the stored picture.
pub fn lend(path: &str) -> Result<String> {
    let root = data_dir().join("stash");
    let p = Path::new(path);
    if !p.starts_with(&root) {
        return Ok(path.to_owned());
    }
    let copy = share(&root, p, &shared())?;
    SWEEP.store(true, Relaxed);
    Ok(copy.to_string_lossy().into_owned())
}
fn share(root: &Path, p: &Path, dir: &Path) -> Result<PathBuf> {
    if !picture(root, p) || !ordinary(p, false) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let plain = read(p)?;
    if !plain.starts_with(PNG) {
        return Err(ErrorKind::InvalidData.into());
    }
    fs::create_dir_all(dir)?;
    if !ordinary(dir, true) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let id = windows::core::GUID::new().map_err(Error::other)?;
    let out = dir.join(format!("Smooth-{id:?}.png"));
    let mut f = fs::File::create_new(&out)?;
    if let Err(e) = f.write_all(&plain) {
        drop(f);
        let _ = fs::remove_file(&out);
        return Err(e);
    }
    Ok(out)
}

/// Called on the existing minute tick. After a crash, the next start picks up leftover copies.
pub fn expire_shares() {
    if SWEEP.swap(false, Relaxed) {
        crate::util::thread("shared pictures", || {
            if sweep(&shared(), SystemTime::now()) {
                SWEEP.store(true, Relaxed);
            }
        });
    }
}
fn sweep(dir: &Path, now: SystemTime) -> bool {
    if !ordinary(dir, true) {
        return false;
    }
    let Ok(files) = fs::read_dir(dir) else { return true };
    let mut pending = false;
    for entry in files.flatten() {
        let path = entry.path();
        let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_prefix("Smooth-")).and_then(|n| n.strip_suffix(".png")) else { continue };
        if id.len() != 36 || !id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }) || !ordinary(&path, false) {
            continue;
        }
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok());
        pending |= age.is_none_or(|age| age < EXPIRE) || fs::remove_file(&path).is_err();
    }
    let _ = fs::remove_dir(dir);
    pending
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_plaintext_on_failure_even_in_a_custom_home() {
        assert!(protect(b"secret", |_| None).is_err());
        assert!(protect(b"secret", |_| Some(vec![])).is_err());
        let encrypted = seal(b"a secret".to_vec()).unwrap();
        assert!(sealed(&encrypted) && !encrypted.windows(6).any(|w| w == b"secret"));
        assert_eq!(unseal(encrypted.clone()).unwrap(), b"a secret");
        assert_eq!(unseal(b"[]".to_vec()).unwrap(), b"[]");
        assert!(unseal(encrypted[..encrypted.len() - 4].to_vec()).is_err());
    }
    #[test]
    fn sharing_leaves_the_original_sealed_and_expires_only_our_copies() {
        let tmp = std::env::temp_dir().join(format!("smooth-vault-{}", std::process::id()));
        let root = tmp.join("stash");
        let dir = tmp.join("out");
        let picture = root.join("0123456789abcdef").join("Picture 2026-12-29 123456.png");
        fs::create_dir_all(picture.parent().unwrap()).unwrap();
        fs::write(&picture, PNG).unwrap();
        protect_picture(&picture).unwrap();
        let encrypted = fs::read(&picture).unwrap();
        assert!(sealed(&encrypted));
        let one = share(&root, &picture, &dir).unwrap();
        let two = share(&root, &picture, &dir).unwrap();
        assert_ne!(one, two);
        assert_eq!(fs::read(&one).unwrap(), PNG);
        assert_eq!(fs::read(&picture).unwrap(), encrypted);
        assert!(share(&root, &root.join(r"..\other.png"), &dir).is_err());
        let other = dir.join("Smooth-family.png");
        fs::write(&other, b"family").unwrap();
        assert!(sweep(&dir, SystemTime::now()));
        assert!(one.exists() && two.exists());
        assert!(!sweep(&dir, SystemTime::now() + EXPIRE + Duration::from_secs(1)));
        assert!(!one.exists() && !two.exists() && other.exists());
        fs::remove_file(&picture).unwrap();
        assert!(replace_existing(&picture, &encrypted).is_err());
        assert!(!picture.exists(), "a removed picture must not be recreated");
        fs::remove_dir_all(tmp).unwrap();
    }
}
