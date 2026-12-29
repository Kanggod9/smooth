//! Keep ordinary settings editable. Only private sources use the current Windows account's key.
use smooth_core::config::Config;
use smooth_platform::{util, vault};
use std::io::{ErrorKind, Result};

const PREFIX: &str = "smooth-dpapi-v1:";

fn addresses(cfg: &mut Config) -> impl Iterator<Item = (&'static str, &mut String)> {
    cfg.feeds.calendars.iter_mut().map(|s| ("calendar", s)).chain(cfg.ai.sources.iter_mut().map(|s| ("usage", s)))
}

/// Runs on the disk writer. A failed seal rejects the whole save.
pub fn encode(mut cfg: Config) -> Result<Vec<u8>> {
    for (purpose, value) in addresses(&mut cfg) {
        let bytes = vault::seal(format!("{purpose}\n{value}").into_bytes())?;
        *value = format!("{PREFIX}{}", util::hex(&bytes));
    }
    cfg.text().map(String::into_bytes)
}

fn open(purpose: &str, hex: &str) -> Result<String> {
    let bytes = util::unhex(hex).ok_or(ErrorKind::InvalidData)?;
    if !vault::sealed(&bytes) {
        return Err(ErrorKind::InvalidData.into());
    }
    let text = String::from_utf8(vault::unseal(bytes)?).map_err(|_| ErrorKind::InvalidData)?;
    let (_, address) = text.split_once('\n').filter(|(kind, _)| *kind == purpose).ok_or(ErrorKind::InvalidData)?;
    Ok(address.to_owned())
}

/// Returns true if addresses written by older versions or a text editor need to be protected.
/// Never use opaque or corrupt data as an address. The caller keeps the old file if this fails.
pub fn unlock(cfg: &mut Config) -> Result<bool> {
    let mut legacy = false;
    for (purpose, value) in addresses(cfg) {
        if let Some(hex) = value.strip_prefix(PREFIX) {
            *value = open(purpose, hex)?;
        } else if value.starts_with("smooth-dpapi-") {
            return Err(ErrorKind::InvalidData.into());
        } else {
            legacy = true;
        }
    }
    Ok(legacy)
}

/// A settings import cannot add or remove private subscriptions on the receiving machine.
pub fn keep_sources(now: &mut Config, incoming: &mut Config) {
    incoming.feeds.calendars = std::mem::take(&mut now.feeds.calendars);
    incoming.ai.sources = std::mem::take(&mut now.ai.sources);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_addresses_and_excludes_them_from_exports() {
        let mut cfg = Config::default();
        cfg.feeds.calendars = vec!["https://example.org/token-private-987.ics".into(), r"C:\secret\personal.ics".into()];
        cfg.ai.sources.push("https://example.org/usage?token=test-key".into());
        cfg.feeds.github = "public-name".into();
        assert!(unlock(&mut cfg).unwrap());
        let bytes = encode(cfg.clone()).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("public-name") && text.contains(PREFIX));
        let mut restored = Config::changed(text).unwrap();
        assert!(!unlock(&mut restored).unwrap());
        assert_eq!(restored, cfg);
        let path = std::env::temp_dir().join(format!("smooth-export-{}.toml", std::process::id()));
        cfg.export(&path).unwrap();
        let export = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        for secret in ["token-private", "personal.ics", "test-key"] {
            assert!(!text.contains(secret) && !export.contains(secret));
        }
        assert!(!export.contains(PREFIX));
        let mut imported = Config::given(&export).unwrap();
        assert!(imported.feeds.calendars.is_empty() && imported.ai.sources.is_empty());
        keep_sources(&mut restored, &mut imported);
        assert_eq!(imported, cfg);
    }
    #[test]
    fn bad_or_swapped_protected_values_are_never_addresses() {
        let mut cfg = Config::default();
        cfg.feeds.calendars.push("https://example.org/private".into());
        let mut disk = Config::parse(&String::from_utf8(encode(cfg).unwrap()).unwrap());
        disk.ai.sources = std::mem::take(&mut disk.feeds.calendars);
        assert!(unlock(&mut disk).is_err());
        for bad in ["smooth-dpapi-v1:00", "smooth-dpapi-v1:abc", "smooth-dpapi-v1:☃", "smooth-dpapi-v2:beef"] {
            disk.ai.sources = vec![bad.into()];
            assert!(unlock(&mut disk).is_err());
        }
    }
}
