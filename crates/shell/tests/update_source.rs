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
