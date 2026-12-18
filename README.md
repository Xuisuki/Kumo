<p align="center">
  <img src="assets/readme/kumo.png" width="100%" alt="Kumo">
</p>

<h1 align="center">Your Telegram drive in Finder</h1>

<p align="center">
  Kumo turns private Telegram channels into a drive on your Mac.<br>
  Drag files onto the drive, preview them with Quick Look and manage the drive from the menu bar.
</p>

<p align="center">
  <a href="https://github.com/Xuisuki/Kumo/releases/download/v1.0.0/Kumo-1.0.0-universal.dmg"><img src="assets/readme/download.svg" width="238" alt="Download Kumo 1.0.0 for Mac (DMG)"></a><br>
  <sub>v1.0.0 · macOS 14+ · Apple Silicon &amp; Intel</sub>
</p>

<p align="center">
  <a href="README.ru.md">Русский</a> · <a href="https://github.com/Xuisuki/Kumo/releases">Releases</a> · <a href="https://github.com/Xuisuki/Kumo/releases/download/v1.0.0/SHA256SUMS">SHA-256</a>
</p>

## Install

Choose one method. Already have Kumo? Use **Settings → General → Check for Updates…**

### One command in Terminal

This requires [Xcode](https://developer.apple.com/xcode/) with Swift 6 or later and stable Rust via [rustup](https://rustup.rs/). If you don’t have them, use the DMG below.

```sh
( installer=$(curl -fsSL https://raw.githubusercontent.com/Xuisuki/Kumo/257e9e04640ccd1fb0ae81612db9eee64e880057/scripts/install.sh) && /bin/bash -c "$installer" )
```

The [installer](https://github.com/Xuisuki/Kumo/blob/257e9e04640ccd1fb0ae81612db9eee64e880057/scripts/install.sh) fetches a pinned Kumo 1.0.0 commit, adds both Rust targets and builds on your Mac. Allow a few minutes. It verifies the local signature, reports Gatekeeper status and installs to `~/Applications/Kumo.app`. It needs no administrator privileges and leaves existing copies untouched.

Open Kumo in Finder or run `open ~/Applications/Kumo.app`.

### Prebuilt DMG

Open the [universal DMG](https://github.com/Xuisuki/Kumo/releases/download/v1.0.0/Kumo-1.0.0-universal.dmg) and drag Kumo to Applications. Launch it from there. No developer tools are required.

> [!IMPORTANT]
> Kumo 1.0.0 is ad hoc signed. It has no Developer ID signature or Apple notarization. macOS may block the first launch. Check the download and read [Apple’s guidance](https://support.apple.com/en-us/102445) before opening it.

<details>
<summary>Verify the downloaded DMG</summary>

In Terminal, run this command in the folder containing the DMG.

```sh
shasum -a 256 Kumo-1.0.0-universal.dmg
```

Compare the result with the DMG entry in [SHA256SUMS](https://github.com/Xuisuki/Kumo/releases/download/v1.0.0/SHA256SUMS). If they differ, discard the download.

</details>

<details>
<summary>How do I check Gatekeeper and the installed app?</summary>

Run these commands in Terminal. For a DMG installation, use `/Applications/Kumo.app` on the last line.

```sh
spctl --status
syspolicy_check distribution "$HOME/Applications/Kumo.app"
```

From a source checkout, run `./scripts/install.sh --check` to locate the app, verify its signature and run the macOS checks. This mode installs nothing and leaves Gatekeeper settings unchanged.

Expect `Adhoc Signed App` and `Notary Ticket Missing` on version 1.0.0. The distribution check will return a nonzero exit code. The local signature checks bundle integrity. Apple has not notarized this build.

The original 1.0.0 DMG can also report `Bad Load Command` for Sparkle. The Terminal build removes that Xcode search path. [Read Apple’s diagnostic guide](https://developer.apple.com/forums/thread/706442).

</details>

## Get started

You need a Telegram account and your own **API ID** and **API Hash**. Kumo includes no shared credentials.

1. **Get your Telegram keys.** Sign in to [API development tools](https://my.telegram.org/apps). If you haven’t registered an app yet, [fill out Telegram’s form](https://core.telegram.org/api/obtaining_api_id). Copy `api_id` and `api_hash` into Kumo’s sign-in window.
2. **Connect your account.** Scan the QR code with Telegram on your phone or sign in with your phone number. Enter your two-step verification password if prompted.
3. **Open the drive.** Click Kumo in the menu bar and open the drive in Finder. Try copying a small file first.

## What you can do

- **Work in Finder.** Create folders, move files and rename them. To pin the drive, drag the folder from **Settings → General** to Finder Favorites.
- **Store large files.** Kumo splits uploads into parts of up to 1,900 MiB. Finder still shows one file.
- **Preview media.** A local read cache lets Quick Look and video playback reuse data you’ve already downloaded.
- **Encrypt new uploads.** Open **Settings → Vault** to encrypt file contents on your Mac before upload.
- **Choose a connection.** Connect directly or configure a Telegram MTProxy or SOCKS5 proxy in **Settings → Network**.
- **Use English or Russian.** Switch languages without restarting Kumo.

## Where your files go

Kumo uploads files to private channels in your Telegram account. A local index keeps track of files and folders. Finder connects to Kumo over NFSv3 on `127.0.0.1`, with no kernel extension to install.

> [!WARNING]
> Deletions sync to Telegram. Keep a separate backup of important files.

**On your Mac.** Kumo stores your Telegram session, API Hash, master key and proxy settings in macOS Keychain. When you open an older profile, Kumo moves the proxy address from its configuration file to Keychain.

**With encryption enabled.** Kumo uses AES-256-CTR for new file contents. Existing uploads stay as they are. File names and paths remain visible in the index. Temporary files and recovered fragments may contain unencrypted data.

## Common questions

<details>
<summary>How do I update Kumo?</summary>

Open **Settings → General** to check for updates or turn off automatic checks. Kumo gets updates from GitHub Releases. Sparkle verifies the Ed25519 signatures on the update feed and disk image. Finish any transfers before restarting Kumo.

</details>

<details>
<summary>What happens if a write is interrupted?</summary>

Open **Settings → General**. If Kumo found unfinished writes, click **Open recovered files**. Check each `.partial` file before uploading it again. It may be incomplete.

</details>

<details>
<summary>How can I check the folder layout?</summary>

Preview a folder rebuild from the local index in Terminal. This command makes no changes.

```sh
app="$HOME/Applications/Kumo.app"
if [ ! -d "$app" ]; then app=/Applications/Kumo.app; fi
"$app/Contents/MacOS/kumod" rebuild-folders --dry-run
```

Removing `--dry-run` creates new Telegram channels and copies files into them. The original channels remain. If the operation stops halfway through, inspect the new channels before retrying.

</details>

## How Kumo is built

**Rust** powers the file system, Telegram transfers, sync and encryption. **Swift 6 and SwiftUI** power the menu bar app, sign-in window and settings. Shell and Python scripts build the app and package the DMG.

## Build from source

You need Xcode with Swift 6 and support for both Mac architectures, stable Rust and rustup. Run these commands from the repository root.

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked
./scripts/package_macos_app.sh
```

The app is built at `dist/Kumo.app`. For a fork, replace the repository URLs and update public key with your own.

<details>
<summary>Project layout and release packaging</summary>

| Directory | Purpose |
| --- | --- |
| [macos/KumoMenuBar](macos/KumoMenuBar) | SwiftUI menu bar app, sign-in and settings |
| [crates/kumo-cli](crates/kumo-cli) | Background service and command-line tools |
| [crates/kumo-core](crates/kumo-core) | File index, sync and encryption |
| [crates/kumo-tg](crates/kumo-tg) | Telegram connection and file transfers |
| [crates/kumo-vfs](crates/kumo-vfs) | File system and read cache |

To package a DMG, install Python’s `ds_store==1.3.1` and put the update signing key in Keychain. Run `./scripts/release.sh`. It packages the app, signs the update feed and verifies both signatures before copying the artifacts to `dist`. Publish the DMG, `appcast.xml` and `SHA256SUMS` together in the same tagged release.

</details>

## Contributors

[**@Xuisuki**](https://github.com/Xuisuki) is the creator and maintainer of Kumo.

## License and credits

Kumo is available under the [MIT License](LICENSE). See [NOTICE](NOTICE) for Solar icon credits and the Sparkle license.
