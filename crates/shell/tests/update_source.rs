//! The updater asks a staged executable both questions before swapping files.
use std::process::Command;

#[test]
fn a_release_identifies_its_version_and_update_repository() {
    use std::os::windows::fs::OpenOptionsExt;
    // Use the same sharing policy as the updater holds across its two compatibility probes.
    let _locked = std::fs::File::options().read(true).share_mode(1).open(env!("CARGO_BIN_EXE_smooth")).unwrap();
    let ask = |option: &str| {
        let reply = Command::new(env!("CARGO_BIN_EXE_smooth")).arg(option).output().unwrap();
        assert!(reply.status.success(), "{option}");
        String::from_utf8(reply.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(ask("--version"), format!("Smooth {}", env!("CARGO_PKG_VERSION")));
    assert_eq!(ask("--update-source"), "Kanggod9/smooth");
}

#[test]
fn offline_verification_rejects_missing_invalid_and_oversized_signatures() {
    use smooth_core::release::{FILE, SIGNATURE_SIZE};
    use std::fs;

    let folder = std::env::temp_dir().join(format!("smooth-verify-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let candidate = folder.join(FILE);
    let signature = folder.join(format!("{FILE}.sig"));
    fs::write(&candidate, b"unsigned candidate").unwrap();
    let reject = || {
        let reply = Command::new(env!("CARGO_BIN_EXE_smooth")).arg("--verify-update").arg(&candidate).arg(env!("CARGO_PKG_VERSION")).output().unwrap();
        assert_eq!(reply.status.code(), Some(1));
        assert!(reply.stdout.is_empty());
        assert!(String::from_utf8(reply.stderr).unwrap().contains("Release verification failed"));
    };
    reject();
    for len in [SIGNATURE_SIZE - 1, SIGNATURE_SIZE, SIGNATURE_SIZE + 1] {
        fs::write(&signature, vec![0; len]).unwrap();
        reject();
    }
    fs::remove_file(signature).unwrap();
    fs::remove_file(candidate).unwrap();
    fs::remove_dir(folder).unwrap();
}
