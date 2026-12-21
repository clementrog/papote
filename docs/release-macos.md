# Release for macOS

One file for Macs with Apple silicon: `scripts/release-macos.sh` builds the app, signs it, has Apple notarize it and puts it in a DMG that opens with a double-click.

## Before the first release

- A "Developer ID Application" certificate in the keychain. Its holder's name shows in the signature
- A notarytool profile: `xcrun notarytool store-credentials <profile>`
- The speech detector: see "Model Setup" in [AGENTS.md](../AGENTS.md)

## Each release

1. Raise `version` in `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml` and `package.json`
2. Commit, then run `SIGN_IDENTITY=<sha1> NOTARY_PROFILE=<profile> scripts/release-macos.sh`
3. Open the DMG on another Mac, or in a virtual machine, and dictate once

`--unsigned` makes a test build. macOS blocks it on any other Mac, so never share it.

There is no update channel. If one is added, it needs its own signing key and its own address in `plugins.updater`, never Handy's.
