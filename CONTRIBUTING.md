# Changing Smooth

Start with [docs/DESIGN.md](docs/DESIGN.md); it is short and says which rules must hold.
Questions about the code are welcome in `#development` on [Discord](https://discord.gg/ypYdthMUR6); bugs and changes belong here on GitHub.

## Building

[Rust](https://rustup.rs) and the Visual Studio C++ build tools are all that is needed.

```
cargo build -p smooth-shell --profile fast     builds in seconds, runs like the release
target\fast\smooth.exe --try                   beside your taskbar, no keys taken
```

Please use `--try` while working. If you do hide the taskbar and something goes wrong, `smooth --restore` brings it back.

## Before you send a change

```
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test --workspace
```

- Logic belongs in `core`, with a test. A bug that can be tested gets a test that failed before the fix.
- A change to a view comes with a picture: `smooth --render home out.png`, dark and light, and once with `de` or `ru`, whose texts are
  longer. It also says which texts did not fit.
- Nothing may run while nothing happens. After a change to timers or animations, look at the processor time of an idle copy.
- Anything near the taskbar must survive `taskkill /F` at any moment.
- `unsafe` stays in `platform`, `compose` and the few window files of `shell`, close to the call that needs it.
- Texts of the interface go through `tr("…")`. English is the key; the other languages are files in `crates/core/src/lang/`, one line each.
  A sentence with a value in it is one text with `{}`, never pieces put together, because the order of words differs.
- New dependencies need a reason. There are few on purpose.

## Languages

A better translation is a change to one line in one file, and very welcome. Another language is a copy of `lang/pl.txt` and its name in
`languages!` in `i18n.rs`; the list in the settings, the detection of the language of Windows and `--render` pick it up, and a test checks that the file has
everything the others have. At the top of a file:

- `@tags`: what Windows calls the language, such as `zh-TW|zh-HK`. Only needed when it is not the name of the file.
- `@plural`: how many forms a number has: `one`, `one-other`, `french`, `latvian`, `czech`, `polish`, `east-slavic`, `lithuanian`,
  `romanian`, `slovenian` or `arabic`. What each of them means stands at `Rule` in `i18n.rs`. The texts with `one|many` as the key need as many forms.
  The number goes in front, or where a form has `{}`. In Arabic, which has six, a form without `{}` stands alone, as "two windows" is one word.
- `@direction`: `rtl` when it is read from right to left. The whole layout turns around then.
- `@digits`: the first of its ten digits, such as `۰`, if they are not `0` to `9`. In the texts themselves write `0` to `9`; they are changed when they are
  shown, and where the region of Windows wants others, it has them.
- `@half_days`: a time in the morning and one in the afternoon on a clock with 12 hours, such as `上午{}|下午{}`. Without it they are `{} AM` and `{} PM`.
- `@long_date`, `@month_year`, `@months` (as in a date), `@months_nominative` (on their own), `@days`, `@days_short`, `@units`.
- `@percent`, `@pair` and `@first_day`, only where they differ: `%{}` in Turkish, `{} : {}` with a no-break space for a name and what is said about it in
  French, which sets the colon apart, and `1er` for the first day of a month.
- `@add_…`: words that are understood when somebody adds an appointment or starts a timer, with commas between them. `@add_short` are those names of days
  that are also ordinary words, `@add_joiners` the words in front of a day or a time ("on", "at"), `@add_at` those of them that only stand before a time.
  `@add_plain` are words that make an hour of a mere number beside a day or at the end ("tomorrow at 5"), `@add_midday` those for 12:00
  (one that needs no day beside it stands in both, such as "ao meio-dia"), and
  `@add_tonight` those for the evening of today ("heute Abend"). `@add_half` adds half an hour behind an hour ("y media"), `@add_more` are words behind it that
  say there is more to come, which is not understood ("a las 9 menos cuarto"), and `@add_endings` what is put behind a number ("15 te").
  `@add_months` are short names of months, besides the ones above, `@add_ordinals` what stands behind the number of a day ("5th"), and `@add_of` what
  stands between the day and the month ("5 de enero"). `@add_date_joiners` go with a date, but not with other days and times ("no dia 5 de março"),
  and `@add_year` stands behind a year. After one of the `@add_articles` a short name of a day is an ordinary word ("the sun", "la mer"). Leave out what the language does not have.

Look at the result with `smooth --render settings-general out.png de`, and at narrow places such as `quick`, `home`, `settings-bar` and `settings-ai`.
The command names the texts that were cut.

## Making a release

1. Put a section named `## x.y.z` first in [CHANGELOG.md](CHANGELOG.md). Set that version in `Cargo.toml`, update the local packages in `Cargo.lock`, and run the workspace and release tests.
2. Push the tested commit to `Kanggod9/smooth`. Wait for CI. Tag that commit with `fork-vx.y.z` so it can coexist with upstream tags. The [release workflow](.github/workflows/release.yml) also recognizes `vx.y.z`.
3. Check the Actions run and download its **draft** release into an empty folder. Confirm the tag and commit, verify the build attestations and SHA-256 hashes for each executable and test the binaries. The x64 file is `smooth.exe`. ARM64 uses `smooth-arm64.exe`.
4. Sign the tested binaries on the publisher’s Windows account with [.github/Sign-Release.ps1](.github/Sign-Release.ps1). Keep the private key out of Actions. Supply the approved hash from the independently verified build.
5. Attach each matching 64-byte `.sig` to the draft. Download the draft again, verify each file and signature and confirm `SHA256SUMS.txt` matches the executables. Publish it as the latest stable release only after those checks pass. With immutable releases, changing a published asset requires a new version.
6. Verify the public downloads and run `smooth.exe --check-update` with a trusted build. Check the reported version and digest. A push to `main` alone never offers an update.

Run the following commands from a trusted checkout in PowerShell 7.2 or later. Replace the example version, paths, approved hash, and key name for your release.

```powershell
gh attestation verify .\out\draft\smooth.exe -R Kanggod9/smooth --signer-workflow Kanggod9/smooth/.github/workflows/release.yml
.\.github\Sign-Release.ps1 -File .\out\draft\smooth.exe -Version 0.7.1 -KeyName $keyName -ExpectedSha256 $approvedHash
.\.github\Sign-Release.ps1 -File .\out\draft\smooth.exe -Version 0.7.1
```

The signer uses a current-user ECDSA P-256 key in the Microsoft Software Key Storage Provider.
The pin in [.github/update-key.hex](.github/update-key.hex) is its public CNG ECC blob in hexadecimal.
Use a dedicated non-exportable signing key. Plan a key rotation while the old key is still available.
Sign a transition build containing the next public key with the old key. If the old key is lost, existing installations need an independently verified manual update.
The optional announcement helper derives its links from `GITHUB_REPOSITORY` and is run separately after publication.

## Reporting a problem

Say which build of Windows you have (`winver`), how many screens and at what scaling, and whether it also happens with `--try`. If Smooth ended by itself,
add `%LOCALAPPDATA%\Smooth\crash.txt`.

## Licence

Contributions to `motion`, `shapes` and `compose` are under MIT or Apache-2.0, at the choice of whoever uses them; everything else is under GPL-3.0.
