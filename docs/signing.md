---
layout: default
title: Code signing and notarization
---

# Code signing and notarization

The [release workflow](https://github.com/irrationalpi2008-bot/vastgrid/blob/main/.github/workflows/release.yml)
can sign the Windows and macOS builds and notarize the macOS one. It is **optional**: every
signing step is skipped when its secrets are missing, so releases without them are unsigned
(macOS builds are ad-hoc signed, which Apple silicon requires) and build exactly as before.
Signing never runs for pull requests or dry runs from a pull request; a tag push or a manual
`workflow_dispatch` run uses the secrets.

Add secrets under **Settings → Secrets and variables → Actions → New repository secret**.
Never commit a certificate, key, `.p12`, `.pfx` or password to the repository.

## What to add

| Platform | Needed secrets | Result |
|---|---|---|
| macOS: sign | `MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`, `MACOS_SIGN_IDENTITY` | `.app` signed (hardened runtime, timestamp) and `.dmg` signed |
| macOS: notarize | the three above + `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` | `.dmg` notarized and stapled |
| Windows, certificate | `WINDOWS_CERT_PFX_BASE64`, `WINDOWS_CERT_PASSWORD` | `vastgrid.exe` and `.msi` signed with `signtool` |
| Windows, Azure Trusted Signing | `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_TS_ENDPOINT`, `AZURE_TS_ACCOUNT`, `AZURE_TS_PROFILE` | `vastgrid.exe` and `.msi` signed |

All secrets of a row must be set for that row to run; a partial set is ignored. For Windows the
certificate method wins if both are configured. The release notes' "unsigned" line is dropped for a
platform once it is signed (macOS: notarized).

## macOS (Developer ID and notarization)

You need a paid [Apple Developer Program](https://developer.apple.com/programs/) membership.

1. **Certificate.** In *Certificates, Identifiers & Profiles* create a **Developer ID Application**
   certificate (upload a CSR made with Keychain Access → Certificate Assistant). Download it and
   double-click to install it in your login keychain.
2. **`MACOS_CERT_P12_BASE64`, `MACOS_CERT_PASSWORD`.** In Keychain Access, under *My Certificates*,
   select the certificate (with its private key), *File → Export Items…* as `.p12` and choose a
   password. That password is `MACOS_CERT_PASSWORD`. Then `base64 -i cert.p12 | pbcopy` gives the
   value of `MACOS_CERT_P12_BASE64`. Delete the `.p12` afterwards.
3. **`MACOS_SIGN_IDENTITY`.** The certificate's full name, as printed by
   `security find-identity -v -p codesigning`, e.g.
   `Developer ID Application: Jane Doe (TEAMID1234)`.
4. **`APPLE_ID`.** The Apple ID (email) of the developer account.
5. **`APPLE_TEAM_ID`.** The 10-character Team ID, under *Membership details* at
   <https://developer.apple.com/account>.
6. **`APPLE_APP_PASSWORD`.** An app-specific password for that Apple ID, created at
   <https://account.apple.com> → *Sign-In and Security* → *App-Specific Passwords*
   ([Apple's instructions](https://support.apple.com/102654)). It is not the Apple ID password.

What the workflow does: imports the certificate into a temporary keychain,
`packaging/macos/package.sh` signs the `.app` and `.dmg`, then `notarytool submit --wait` sends the
`.dmg`. The step fails unless the status is `Accepted` (the notary log is printed otherwise), then
runs `stapler staple` and `stapler validate`. The `.zip` holds the same signed and notarized app but
without a stapled ticket, so its first launch needs a network connection for Gatekeeper's check.

## Windows

Either method signs `vastgrid.exe` before it is zipped and wrapped in the `.msi`, then signs the
`.msi`, and the job verifies the `.exe` and `.msi` with `Get-AuthenticodeSignature` (the `.exe` and the `.msi`).

### Certificate (`.pfx`)

Works only with a certificate whose private key you can export. Since 2023 most CAs deliver OV
and EV keys only on hardware tokens or cloud HSMs, which cannot be exported; use Azure Trusted
Signing (below) or a CA that sells an exportable software key.

1. Buy a code-signing certificate and export it with its private key as `.pfx`, protected by a password.
2. `WINDOWS_CERT_PASSWORD`: that password.
3. `WINDOWS_CERT_PFX_BASE64`: `base64 -w0 cert.pfx` (Linux) or
   `[Convert]::ToBase64String([IO.File]::ReadAllBytes('cert.pfx'))` (PowerShell).

Signing uses SHA-256 and DigiCert's public timestamp server.

### Azure Trusted Signing

No certificate file; signing keys stay in Azure. Needs an Azure subscription and an organization
or individual identity that Microsoft can validate (availability varies by region and country).
Microsoft's docs: <https://learn.microsoft.com/azure/trusted-signing/>.

1. Create a **Trusted Signing account** and complete identity validation, then create a
   **certificate profile** (Public Trust).
2. `AZURE_TS_ENDPOINT`: the account's regional endpoint, e.g. `https://eus.codesigning.azure.net`.
   `AZURE_TS_ACCOUNT`: the account name. `AZURE_TS_PROFILE`: the certificate profile name.
3. Register an app in Microsoft Entra ID (*App registrations → New registration*), add a client
   secret, and assign it the **Trusted Signing Certificate Profile Signer** role on the account.
   `AZURE_TENANT_ID` and `AZURE_CLIENT_ID` are on the app's overview page; `AZURE_CLIENT_SECRET` is
   the secret's *value* (shown once).

The workflow uses [`azure/trusted-signing-action`](https://github.com/Azure/trusted-signing-action)
with Microsoft's RFC 3161 timestamp server.

## Checking the result

Run **Actions → release → Run workflow** on a branch (a dry run: nothing is tagged or published)
after adding the secrets. The job log says `Windows signing method: pfx|azure|none`, and macOS
shows the notarization status. Then on a downloaded build:

```sh
spctl -a -t open --context context:primary-signature -vv vastgrid-*-macos-universal.dmg
xcrun stapler validate vastgrid-*-macos-universal.dmg
```
```powershell
Get-AuthenticodeSignature .\vastgrid-*-x86_64.msi | Format-List Status, SignerCertificate
```

Rotate or remove a secret at any time; the next run falls back to the unsigned path. When the
signed builds are published, update the README's install section, which still describes the
one-time OS prompts for unsigned binaries.
