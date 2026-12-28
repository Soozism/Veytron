# Packaging

Release formats per Baseline v3.2 (`docs/07-product/packaging-and-update.md`):
signed MSI on Windows (per-user, no admin), `deb` + `tar.gz` on Linux
(per-user tarball install, systemd user service or XDG autostart
fallback), `dmg` with notarization on macOS after CI exists (not an
MVP blocker, not built here).

## Windows (MSI)

- Definition: `windows/veytron.wxs` (WiX v4/v5, per-user,
  `%LocalAppData%\Programs\Veytron\versions\<version>\veytron.exe`,
  HKCU Run autostart, downgrade refused).
- Build: `pwsh packaging/windows/build-msi.ps1 -Version <version>`
  on a Windows machine with the WiX toolset installed.
- Signing is a separate, optional step that requires a code-signing
  certificate owned by the release owner:
  `-CertThumbprint <thumbprint>` signs the binary before packaging
  and the MSI after, and verifies both with `signtool verify /pa`.
  Without a certificate the script builds an **unsigned** MSI and
  says so; it must not be published as a signed release. No
  certificate is bundled with this repository, and no signed artifact
  is claimed until the owner provides one and the build runs on
  Windows.

## Linux (tarball + deb)

- Build: `packaging/linux/build-linux.sh [version] [binary]` produces
  `dist/veytron-<version>-linux-<arch>.tar.gz`,
  `dist/veytron_<version>_<arch>.deb` (when `dpkg-deb` exists) and
  `dist/SHA256SUMS`.
- Tarball install is per-user and needs no admin:
  extract, run `./install.sh`. Layout is side by side
  (`~/.local/lib/veytron/versions/<version>/`, `current` symlink,
  `~/.local/bin/veytron`), autostart via systemd user service or XDG
  autostart fallback, and the installer prints `veytron doctor` so
  the sandbox level actually available (Landlock baseline, degraded
  primitives named) is labeled honestly, never hidden.
- The `.deb` installs `/usr/bin/veytron`, a systemd user unit, and the
  polkit action `org.veytron.reauth` to
  `/usr/share/polkit-1/actions/` (required for OS re-authentication
  of security grants on Linux; see `docs/dev/decisions-os-reauth.md`).
  The per-user tarball ships the same file under `share/`; installing
  it system-wide needs an admin command, which the installer prints
  when the action is absent.
- Archive signing (minisign/TUF-lite metadata) is a release-pipeline
  step with the offline release key; the hashes in `SHA256SUMS` are
  what the update metadata pins. Unsigned local builds are for
  development and verification only.

## Update and rollback

Implemented in `crates/veytron-cli/src/update.rs`, exposed as
`veytron update status|install|rollback`:

- Versioned directories with an atomic pointer flip
  (`current.json`, temp file + fsync + rename); a running binary is
  never replaced in place.
- TUF-lite metadata verification before install: monotonic sequence
  (replayed metadata refused), expiry, anti-rollback floor, artifact
  SHA-256, and a detached Ed25519 signature over the metadata
  verified in the client against the release public key pinned in
  the binary (`PINNED_UPDATE_PUBLIC_KEY` in
  `crates/veytron-cli/src/update.rs`). There is no signer flag or
  metadata field: metadata signed by any other key is refused. The
  pinned key is currently a placeholder whose private half was
  generated and discarded; the release owner must pin the
  production offline key before any signed release ships, and until
  then every update install fails closed.
- Update install and rollback require an interactive terminal,
  `--confirm` after reviewing the verified metadata/versions, and
  OS re-authentication (Windows Hello or polkit), failing closed
  on any refusal.
- Post-install self-test (`veytron --version`); failure flips the
  pointer back automatically.
- Expand/contract migration guard: rollback is refused across a
  contract migration the target binary cannot read, unless the user
  explicitly accepts restoring the pre-migration backup and its
  data-loss window (`--accept-backup-restore`).
- Update never creates grants, changes policy, or moves secrets;
  provider keys stay in the OS keychain.
