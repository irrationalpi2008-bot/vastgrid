---
layout: default
title: Releasing vastgrid
---

# Releasing vastgrid

Releases are built by [`.github/workflows/release.yml`](https://github.com/irrationalpi2008-bot/vastgrid/blob/main/.github/workflows/release.yml)
from the scripts in [`packaging/`](https://github.com/irrationalpi2008-bot/vastgrid/tree/main/packaging).

## What gets built

| Job | Runner | Output |
|---|---|---|
| `linux` | `ubuntu-22.04` (glibc 2.35 baseline) | `vastgrid-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz`, `vastgrid_X.Y.Z_amd64.deb`, `vastgrid-X.Y.Z-x86_64.AppImage` |
| `macos` | `macos-latest` | `vastgrid-X.Y.Z-macos-universal.dmg`, `vastgrid-X.Y.Z-macos-universal.zip` (arm64 + x86_64 `lipo`, macOS 11+) |
| `windows` | `windows-latest` | `vastgrid-X.Y.Z-x86_64.msi` (WiX 5), `vastgrid-X.Y.Z-x86_64-pc-windows-msvc.zip` |
| `checksums` | `ubuntu-latest` | `SHA256SUMS.txt` over all of the above; fills and publishes the draft GitHub Release on a tag |

Every platform job smoke-tests what it built before uploading: `--version` from each package
(the tarball, the AppImage, the installed `.deb`; the `.zip` and the mounted `.dmg`, including the
x86_64 slice through Rosetta; the portable `.zip` and an `msiexec` install/uninstall), the macOS
code signature and universal slices, and a GUI launch that opens a small CSV and must still be
running 8 seconds later (Linux under Xvfb; on Windows, whose CI runners have no OpenGL 3.3
driver, the native attempt is logged and the check falls back to Mesa's llvmpipe software
`opengl32.dll`, pinned by hash, placed next to a copy of the exe; Mesa is never shipped).

All binaries are built with the workspace release profile (`lto = "fat"`, `codegen-units = 1`,
`panic = "abort"`, stripped) and `--locked`.

## Dry run

Any of these runs the whole pipeline without publishing anything:

- **Actions → release → Run workflow** (`workflow_dispatch`; the workflow must be on the default
  branch for the button to appear, but you can pick any branch to build), or
  `gh workflow run release.yml --ref <branch>`.
- A pull request that changes `packaging/**` or `release.yml`.

The packages are attached to the workflow run as artifacts (`vastgrid-linux`, `vastgrid-macos`,
`vastgrid-windows`, `SHA256SUMS`), and the run summary lists the checksums.

## Cutting a release

1. Bump `version` in the root `Cargo.toml` `[workspace.package]` (all crates share it) and run
   `cargo check` so `Cargo.lock` follows. Release candidates use a suffix, e.g. `0.2.0-rc.1`.
2. Move the `## [Unreleased]` entries in `CHANGELOG.md` under a new `## [X.Y.Z]` heading. That
   section becomes the GitHub release notes.
3. Merge both through a normal pull request with green CI.
4. Create the draft release the workflow fills and publishes, then tag the merge commit and push
   the tag:

   ```sh
   gh release create vX.Y.Z --draft --title "vastgrid X.Y.Z" --notes ""
   git tag -a vX.Y.Z -m "vastgrid X.Y.Z" && git push origin vX.Y.Z
   ```

The `meta` job refuses a tag that does not equal `v` + the Cargo version. A version with a `-`
suffix is published as a pre-release. The MSI drops the suffix (MSI versions are numeric), so
install a release candidate over an older one rather than over the final release.

When GitHub has no macOS runner, that job is cancelled and the release is published without the macOS
files; `gh run rerun <run> --failed` builds and adds them. If a platform job fails on a tag, nothing is
published; fix it on `main`, delete the tag
(`git push origin :vX.Y.Z`) and tag again.

## Code signing

Signing is wired in but off: each step runs only when its secrets exist, and never for pull
requests. Without them the builds are unsigned (macOS ones ad-hoc signed, which Apple silicon
requires). The exact secrets and how to obtain them (Apple Developer ID and notarization, a
Windows `.pfx` certificate, or Azure Trusted Signing) are in [Code signing and notarization](signing.md).

### Linux

Linux packages are not usually signed individually. To let users verify the release, sign the
checksum file: add a `GPG_PRIVATE_KEY` secret, import it in the `checksums` job and run
`gpg --armor --detach-sign SHA256SUMS.txt` before publishing, then publish the public key in the
README.

## Local packaging

The scripts run outside CI too (paths are relative to the repository root):

```sh
cargo build --release -p vg-app
packaging/linux/package.sh target/release/vastgrid 0.1.0 dist      # needs dpkg-deb, appimagetool
packaging/macos/package.sh target/release/vastgrid 0.1.0 dist      # on macOS
pwsh packaging/windows/package.ps1 -Exe target/release/vastgrid.exe -Version 0.1.0 -Out dist
```

`SKIP_APPIMAGE=1` skips the AppImage on Linux. The `packaging/smoke/` scripts run the same checks
as CI against a `dist` directory.
