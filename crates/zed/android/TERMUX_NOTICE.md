# Third-Party License & Attribution Notice: Termux

The Android build of Suzuri integrates the Termux bootstrap environment and
package manager (`pkg`, `apt`, `dpkg`, and core Unix utilities) so Suzuri's
built-in terminal provides a full Termux userland at
`/data/data/com.termux/files/usr`.

## Upstream Sources & Licenses

1. **Termux App** (`../termux-app`, `https://github.com/termux/termux-app`)
   - **License**: GNU General Public License v3.0 only (`GPL-3.0-only`).
   - **Referenced components**: Bootstrap extraction, symlink creation, second-stage
     execution, environment setup, and SAF document provider in
     [`TermuxBootstrap.java`](java/app/suzuri/TermuxBootstrap.java),
     [`SuzuriDocumentsProvider.java`](java/app/suzuri/SuzuriDocumentsProvider.java)
     (derived from `TermuxDocumentsProvider.java`), and
     [`suzuri_android.rs`](../../suzuri_android/src/suzuri_android.rs) were
     derived from `TermuxInstaller.java`, `TermuxDocumentsProvider.java`, and
     `TermuxShellEnvironment.java`.

2. **Termux Bootstrap Archive** (`bootstrap-<arch>.zip`, e.g.,
   `bootstrap-2026.02.12-r1+apt.android-7`, `https://github.com/termux/termux-packages`)
   - **Licenses**: Each packaged binary, library, and data file inside the
     bootstrap archive is distributed under its respective upstream open-source
     license (see `$PREFIX/share/doc/<package>/copyright` once extracted).

## License Compatibility in Suzuri

- Suzuri's application crates (`crates/zed`, `crates/terminal`,
  `crates/suzuri_android`) are licensed under `GPL-3.0-or-later`
  ([`LICENSE-GPL`](../../../LICENSE-GPL)), which is compatible with
  `GPL-3.0-only` under GPLv3 Section 7 / downstream combination terms for the
  distributed Android APK.
- All Termux-derived Java/Rust code and notices are kept strictly within the
  GPL-licensed Suzuri crates (`crates/zed/android/`, `crates/terminal/`,
  `crates/suzuri_android/`); Apache-2.0-licensed library crates (`gpui`,
  `gpui_android`, `util`) contain no GPL-3.0 code.

## Package Channel

A build can ship without the Termux bootstrap archive and install its own
profile from a package channel instead (`PLAN_termux_avm_pkg.md`, Task 4.3).
The channel is chosen by the build, never by the source tree:
`script/package-apk` substitutes `SUZURI_CHANNEL_URL`, `SUZURI_CHANNEL_SIGNER`
and `SUZURI_CHANNEL_EPOCH` into
[`TermuxBootstrap.java`](java/app/suzuri/TermuxBootstrap.java), which then

1. fetches `claims/<epoch>.claim` from that channel,
2. runs `avm-pkg claim verify` against the build's ML-DSA-65 public key and
   epoch, and
3. runs `avm-pkg install tier0-bootstrap --allow-signer <key>`.

The channel's signing key is ML-DSA-65 (FIPS 204). Its public key is the only
part that reaches the APK; the 32-byte seed stays in the build environment and
never enters this repository. `script/publish-channel` writes the channel, and
`stable/claims/<epoch>.claim` names the packs and the package versions a device
will accept. A build that names no channel hydrates nothing and keeps the
Termux prefix described above.

The current test channel is `https-static://linux.airma.de/suzuri/channel`,
channel `stable`, epoch `1`, and it publishes `tier0-bootstrap`. That package
is repacked from the Termux mirror's own `.deb` payloads for the `com.termux`
application id, so it installs only in the sideload build. `script/stage-tier0`
stages it from the mirror index pinned in
[`termux-mirror.sha256`](termux-mirror.sha256), and
`.github/workflows/pkg-termux-avm.yml` publishes it. The channel is signed by a
test key: the seed is not a release key and its public key is only in test
builds.
