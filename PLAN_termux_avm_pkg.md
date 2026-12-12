# PLAN_termux_avm_pkg — Converting Termux Packages into `avm-pkg` Packages for Suzuri

**Status (2026-12-08): Design / Ready for Sprint 1.** Inspired by [`../australVM/PLAN_avm_pkg.md`](../australVM/PLAN_avm_pkg.md) (Sprints 1–9 + §11 Sprint 10) and built directly on top of the partial implementation already shipped in [`../australVM/safestos/pkg/`](../australVM/safestos/pkg/), [`../australVM/scripts/pkg-bootstrap-chain`](../australVM/scripts/pkg-bootstrap-chain), and [`../australVM/.github/workflows/pkg-chain.yml`](../australVM/.github/workflows/pkg-chain.yml). It targets **per-package isolated store paths** (`/data/data/app.suzuri/files/s/<26-char-b32>-<name>/`) and a **zero-prebuilt-NDK, full-source tiny-seed bootstrap** starting from `stage0-posix`'s 357-byte `hex0` seed (`hex0 → M2-Planet → tcc → musl → gcc → clang/lld → AOSP Bionic`), with [`../australVM/mm0/`](../australVM/mm0/) (`MMC` + `mm0-c`) scoped as an optional security-verification track for `avm-pkg`'s runtime verifier/auditor. It also specifies Suzuri's **optional `mathed`-style math-capable terminal & interactive document mode** built natively on **RaTeX + GPUI** ([`math_render`](crates/math_render/src/math_render.rs) + [`markdown_live_preview`](crates/markdown_live_preview/src/markdown_live_preview.rs) + [`terminal_view`](crates/terminal_view/src/terminal_markdown.rs) + [`wayland_view`](crates/wayland_view/src/wayland_view.rs), zero Typst), pairing live inline/display LaTeX math with block-level embedded Bionic terminals and Wayland apps from `avm-pkg`.

> **Honesty rule (from `PLAN_avm_pkg.md` / `PLAN_valen` §5):** A gate that has not run, or cannot run on the host, is recorded as *not covered* (or explicitly qualified as static ELF/APK inspection vs. a live Waydroid device run)—never marked as passing by inference.

---

## §1 Motivation & Architectural Synthesis

This plan settles how to publish **Suzuri** on official **F-Droid** with a native Android Bionic userland (`pkg`-equivalent package installation, shells, compilers, LSPs, and Wayland apps like `foot`), true **per-package Nix-style library isolation**, a **full-source tiny-seed compiler bootstrap**, and zero paid build farm or upstream Termux mirror collisions:

1. **Unique Android Application ID (`com.termux` → `app.suzuri`):**
   Official F-Droid keys its catalog, metadata (`metadata/<applicationId>.yml`), and update signing on a unique `applicationId`, and `com.termux` is already held by upstream Termux. Renaming `package="com.termux"` → `package="app.suzuri"` and `android:authorities="com.termux.documents"` → `android:authorities="app.suzuri.documents"` in [`crates/zed/android/AndroidManifest.xml`](crates/zed/android/AndroidManifest.xml#L16-L60) makes Suzuri side-by-side installable with Termux. Notably, `app.suzuri` is **10 characters**—identical in length to `com.termux`.

2. **Per-Package Isolated Store Paths Without Breaking Android Rules:**
   Every installed package lives in its own isolated store directory under one short shared root:
   ```text
   /data/data/app.suzuri/files/s/<26-char-base32-hash>-<name>/{bin,lib,libexec,share,etc,include}
   ```
   - **Kernel limit math:** `/data/data/app.suzuri/files/s/` (30B) + 26-char base32 128-bit BLAKE3 prefix + `-bash/bin/bash` = **~70 bytes**, fitting comfortably inside Linux's 127-byte `#!` shebang limit and 108-byte `AF_UNIX` `sun_path` limit.
   - **Android Bionic `$ORIGIN` resolution:** Android's Bionic `linker64` natively supports `$ORIGIN` in `DT_RUNPATH` since API 24 (`minSdkVersion = 26` in Suzuri), resolving `$ORIGIN` to the real directory of the ELF target (so symlinks in `profile/bin/` still resolve `$ORIGIN` inside `s/<self>/bin/`). Because every package shares `files/s/`, cross-package linking uses purely relative entries (`$ORIGIN/../lib:$ORIGIN/../../<dep-dir>/lib:...`): two apps can simultaneously link incompatible versions of `libssl.so` while staying completely free of absolute `RPATH`s.

3. **Why `termux/termux-packages` (Bionic) over `proot`, `nixpkgs`→Bionic, or native `glibc`:**
   - *Upstream Termux `.deb`s are not wrapped Debian packages:* Direct inspection of `../termux-app/app/src/main/cpp/bootstrap-aarch64.zip` confirms Termux binaries (`bin/bash`, `bin/dpkg`, `lib/libapt-pkg.so`) use `/system/bin/linker64`, Android shims (`libandroid-support.so`, `libandroid-glob.so`, `libc++_shared.so`), hardcoded `/data/data/com.termux/files/usr/lib` `DT_RUNPATH`, and `.rodata` `/data/data/com.termux/...` literals. Android's UID/SELinux sandbox blocks `app.suzuri` from touching `/data/data/com.termux`.
   - *`proot` (`nix-on-droid` / `proot-distro`):* `ptrace` interception costs ~1.5x–3x on builds/scripts and ~3x–10x on metadata/I/O-heavy tools (LSP indexing, `git status`, Nix evaluation), needs `PROOT_NO_SECCOMP=1` on some kernels, and occupies `ptrace` (breaking `gdb`/`lldb`/`strace`).
   - *Cross-compiling `nixpkgs` to Bionic (`pkgsCross.aarch64-android`):* Tier-3/fragile, lacks Termux's Android shims and thousands of Bionic/Wayland patches, and gets **0% `cache.nixos.org` hits** once targeting both Bionic and a custom store path.
   - *Patched native `glibc` without `proot`:* Gets 0% `cache.nixos.org` hits, cannot `dlopen` Android's Bionic GPU/Vulkan drivers (`libvulkan.so`, `libEGL.so`), and requires manual `/etc/resolv.conf` DNS syncing.
   - *Converting `termux/termux-packages` → isolated `avm-pkg`:* Keeps 100% of Termux's Android Bionic/Wayland patches (`foot`, `mesa`, compilers, LSPs) and native OS DNS/seccomp/Vulkan integration, while gaining Nix-style isolated store paths, FastCDC deduplication, and full-source compiler bootstrapping.

4. **Zero Prebuilt NDK + Full-Source `stage0-posix` Seed, Zero Paid Build Farm, ~$0/mo R2:**
   - Rather than relying permanently on a large opaque prebuilt NDK tarball or prebuilt `tcc`, the target Stage-0 bootstrap starts from a **357-byte auditable `hex0` seed** (`stage0-posix`), compiles **`M2-Planet` → `tcc` → `musl` → `busybox` → `gcc` → `clang`/`lld`**, and synthesizes the AOSP Bionic sysroot from open-source AOSP headers, `*.map.txt` symbol maps, CRT C/asm, and LLVM `compiler-rt`/`libc++`.
   - Full `termux-main` across all 4 arches is ~27.5 GB (`aarch64` alone is ~8–12 GB raw; IDE + Wayland + toolchains is <1.5 GB). FastCDC `8K/32K/128K` + zstd LSM covers (`GAVMPK02`) keep storage well inside **Cloudflare R2** (10 GB free, ~$0.015/GB/mo beyond, **$0 egress**). Free public-repo **GitHub Actions** runners (`ubuntu-latest`: 4 vCPU, 16 GB RAM, ~40–45 GB free SSD after removing preinstalled bloat, 6h job cap) build both packages and Suzuri's APK.

5. **Official F-Droid Eligibility & Dual Provenance:**
   - Zero prebuilt blobs bundled inside the APK (retire `assets/termux/bootstrap.zip`; hydrate Tier 0 from R2 on first launch verified by pinned ML-DSA-65 keys + `D24` claims).
   - Keep `targetSdkVersion=28` ([AndroidManifest.xml](crates/zed/android/AndroidManifest.xml#L21), explicitly allowed by F-Droid for terminal/IDE apps executing binaries inside app-private storage under Android 10+ W^X).
   - Pair `avm-manifest` ML-DSA-65 + `D24` claims with GitHub Actions `actions/attest-build-provenance` (Sigstore/SLSA/Rekor) and `apksigcopier` (with optional `MMC` + `mm0-c` verification for on-device runtime gates).

6. **Optional `mathed`-Style Math-Capable Terminal via RaTeX + GPUI (Zero Typst):**
   - Instead of embedding `../emthin/`'s Typst compiler and full-page CPU rasterization inside Suzuri's Android binary, the optional math-capable terminal / interactive document mode builds directly on **RaTeX + GPUI**, matching the live math pipeline already shipped in Suzuri's markdown WYSIWYG editor (`markdown_live_preview` + `math_render`).
   - This keeps zero Typst compiler bloat in the APK (preserving <16 GB RAM / <45 GB disk CI builds and F-Droid reproducibility), keeps math visually identical between markdown notes and terminal/notebook panes, uses native GPUI GPU rendering with async background SVG caching (`cx.background_spawn`), and hosts live Bionic PTYs and Wayland apps (`foot`, plotters, CAS GUIs) as **block-level embedded figures** while leaving the classic terminal completely untouched when disabled.

---

## §2 What Already Exists (Code-Level Baseline & Exact Gaps)

### Shipped in `../australVM/` (Partial Implementation Audit)

1. **`avm-exec/src/builder.rs` (`canonical_archive`, lines 916–1064, & `stdenv.build`):**
   - Already packs output trees into deterministic **canonical ustar archives** (`BTreeMap<String, Entry>` sorted by relative UTF-8 path; `mtime`, `uid`, `gid` zeroed; modes `0755`/`0644`/`0777`), hashed with BLAKE3 as `tree_digest` and stored via `BuildStore::put_output`.
   - *Exact gaps discovered:* `push_header` (line 1018) rejects symlink targets `> 100`B and `split_ustar_name` (line 1042) rejects paths `> 255`B (`BuildError::PathTooLong`); also buffers whole archives in `Vec<u8>`. Needs deterministic PAX extended headers (`typeflag = b'x'`, sorted `path`/`linkpath` keys only, `mtime=0`) plus streaming encode/decode.

2. **`avm-exec/src/elf_audit.rs` (`Target`, `audit`, lines 182–287, & `check`, lines 293–330):**
   - Already implements `Target::AndroidAarch64`, `required_interp = Some("/system/bin/linker64")`, `required_page_align = 0x4000`, and `AuditError::AbsolutePath` on `DT_RPATH`/`DT_RUNPATH`.
   - *Three exact bugs/gaps discovered:*
     1. **`check()` rejects shared libraries:** Lines 295–315 unconditionally require `entry != 0` (`EntryZero`) and `PT_INTERP == Some("/system/bin/linker64")`, failing every Android `.so` (`ET_DYN`, `e_entry == 0`, no `PT_INTERP`). Needs an explicit `ElfRole::Executable` vs `ElfRole::SharedLibrary` split.
     2. **16 KiB `p_align` bug:** Line 236 computes `page_align = page_align.max(p_align)` across `PT_LOAD` segments instead of tracking the **minimum** `p_align`, letting a mixed `0x4000`/`0x1000` ELF slip past audit.
     3. **Hardcoded prefix & missing `.rodata` scanner:** Line 87 hardcodes `Target::AndroidAarch64::default_prefix()` as `"/data/data/com.termux/files/usr"`, and `elf_audit.rs` does not yet validate relative cross-package `$ORIGIN/../../<dep>/lib` entries or scan `.rodata` for leaked `/data/data/` paths.

3. **`avm-cli/src/main.rs` (`resolve_prefix`, `cmd_init`, `cmd_install`, `record_install`, `build-chain`, `claim`):**
   - Sprint 10 Task 10.1 partially shipped: `resolve_prefix` (`--prefix` > `AVM_PREFIX` > `plan.json` `"prefix"` > `Target::default_prefix()`, lines 297–313), `LAYOUT_DIRS` (line 292), `cmd_init` (line 530), `cmd_install` (lines 570–671), `record_install` writing `<prefix>/etc/avm/installed.toml` (lines 676–707).
   - `build-chain` + [`../australVM/scripts/pkg-bootstrap-chain`](../australVM/scripts/pkg-bootstrap-chain) + [`../australVM/.github/workflows/pkg-chain.yml`](../australVM/.github/workflows/pkg-chain.yml) already drive `plan.json` DAG builds inside `pivot_root` with fixed guest root `/avm/work/stages/<name>`, emitting `tree_digest` / `stored_digest` reports and verifying two-work-root path independence on Ubuntu 24.04 runners (including AppArmor `unprivileged_userns`).
   - *Exact gaps:* `cmd_install` projects only one raw file (`lib/avm/<name>-<version>` + `bin/<name>`), does not extract canonical ustar trees into `s/<26-b32>-<name>/` or link `profile/`, does not enforce `--allow-signer`, does not expand `@STORE_ROOT@`/`@SELF@`, writes `installed.toml` without `flock`/atomic rename or full file BLAKE3 hashes, and lacks `remove`/`upgrade`, transitive `depends` resolution, and remote `PackRepo` pulls.

4. **`avm-manifest/src/lib.rs` (`FORMAT_V4`, lines 50–108) & `claim.rs` (`D24`):**
   - Ships `FORMAT_V4` (ML-DSA-65 FIPS 204: 1952B pubkey, 3309B sig, `CHUNKER_PROFILE_FASTCDC_2020 = 2`) and `D24` claims (`avm-pkg claim sign` / `claim verify`).
   - *Exact gap:* Needs `FORMAT_V5` adding `prefix_profile` and `prefix_mode` (`Relocatable` vs `Pinned`) while keeping `FORMAT_V4` verifiable.

5. **`avm-cas/src/pack_repo.rs`, `deploy.rs`, & `sigv4.rs`:**
   - `PackRepo` supports `fs:`, HTTP/2+HTTP/3 (`POST /packs/plan` + `Range`), and `s3://<bucket>/<prefix>` SigV4 (`packs/`, `covers/`, `manifests/`, `derivations/`, two-range-request trailer+index lookup). `Deployment` (`deploy.rs`) supports atomic `current`/`previous` symlink switching and `rollback`.
   - *Exact gap:* Add an unauthenticated **static HTTPS `Range` read mode** (`https-static:`) reusing the `s3://` two-range trailer+index lookup so Android devices can pull directly from public Cloudflare R2 without an `avm-pkg serve` server.

6. **`mm0-c` & MM0 specs (`../australVM/_build/mm0-c-*`, `../australVM/mm0/*.mm0`) — optional runtime-verification reference:**
   - `mm0-c` (<3 kLoC C `.mmb` binary proof verifier) is already built in `../australVM`, and `MMC` (`mm0-rs`) compiles programs in the MMC language with machine-checked `.mmb` proofs (neither compiles ISO C99). Rather than inserting `mm0-c` into Stage 0 of the C compiler chain, it remains available as an optional track for proving security-critical runtime gates (`elf_audit`, manifest/signature check, canonical archive extraction).

### Shipped in `suzuri`
- [`crates/zed/android/AndroidManifest.xml`](crates/zed/android/AndroidManifest.xml#L16-L60): Only 2 hardcoded `com.termux` refs (`package` line 17, `android:authorities` line 53).
- [`TermuxBootstrap.java`](crates/zed/android/java/app/suzuri/TermuxBootstrap.java#L48-L55), [`SuzuriDocumentsProvider.java`](crates/zed/android/java/app/suzuri/SuzuriDocumentsProvider.java#L51-L58), & [`suzuri_android.rs`](crates/suzuri_android/src/suzuri_android.rs#L74-L156): Already resolve `context.getPackageName()` / `termux_files_dir` dynamically.
- [`script/package-apk`](script/package-apk): Standalone packager with `--package`; gaps at lines 242–244 (`android:authorities` not renamed), line 269 (unsorted `.class` list before `d8`), lines 249 & 272 (`jar --update` timestamps).
- [`Cargo.toml`](Cargo.toml): `[profile.release]` (`debug = "limited"`, `lto = "thin"`) yields 19 GB `target/` and 1.9 GB `libsuzuri.so` → 120 MB APK; needs `CARGO_PROFILE_RELEASE_DEBUG=0` for 16 GB RAM / 45 GB disk CI runners.
- [`crates/math_render/src/math_render.rs`](crates/math_render/src/math_render.rs#L1-L228) (`GPL-3.0-or-later`, RaTeX `0.1.14` in [`Cargo.toml`](Cargo.toml#L910-L913)): `render_to_svg` parses LaTeX with `ratex-parser` / `ratex-layout` / `ratex-svg`, emits outline-only `<path>` SVGs (`embed_glyphs: true` + `embed-fonts`, requiring no font database in `usvg`/`resvg`), compensates coverage-raster lightness via `GLYPH_WEIGHT_EM = 0.012`, and returns `RenderedMath { svg, width_em, height_em, depth_em }` + `baseline_fraction()`.
- [`crates/markdown_live_preview/src/markdown_live_preview.rs`](crates/markdown_live_preview/src/markdown_live_preview.rs#L1782-L1840) (`GPL-3.0-or-later`): Ships Obsidian-style WYSIWYG live math with reveal-on-caret — inline `$...$` via `Concealment` + `FoldPlaceholder` ([lines 1931–1965](crates/markdown_live_preview/src/markdown_live_preview.rs#L1931-L1965), [lines 3447–3498](crates/markdown_live_preview/src/markdown_live_preview.rs#L3447-L3498)), baseline alignment (`InlineMathLayout`, [lines 3260–3318](crates/markdown_live_preview/src/markdown_live_preview.rs#L3260-L3318)) + row height growth (`apply_math_line_styles`, [lines 1782–1840](crates/markdown_live_preview/src/markdown_live_preview.rs#L1782-L1840)), display `$$...$$` via `BlockProperties` (`BlockPlacement::Replace`/`Below`, `render_math_block`, [lines 7739–7830](crates/markdown_live_preview/src/markdown_live_preview.rs#L7739-L7830)), async `cx.background_spawn` `MathCache` (`request_math_render`, [lines 3087–3136](crates/markdown_live_preview/src/markdown_live_preview.rs#L3087-L3136)), wavy diagnostic fallback (`math_source_fallback`, [lines 3217–3239](crates/markdown_live_preview/src/markdown_live_preview.rs#L3217-L3239)), and visual baseline coverage (`run_math_rendering_visual_tests` in [`visual_test_runner.rs`](crates/zed/src/visual_test_runner.rs#L4360)).
- [`crates/terminal_view/src/terminal_markdown.rs`](crates/terminal_view/src/terminal_markdown.rs#L1-L571) & [`terminal_element.rs`](crates/terminal_view/src/terminal_element.rs#L2105-L2150): Already overlays fenced ```` ``` ```` markdown+math blocks over terminal grid rows via `math_render::render_to_svg` (`MATH_FONT_SCALE = 1.21`), skipping `cursor_line`. *Exact gaps vs `mathed` and `markdown_live_preview`:* (a) unconditional — not yet gated behind an opt-in [`TerminalSettings`](crates/terminal/src/terminal_settings.rs#L21-L55) mode; (b) calls `math_render::render_to_svg` synchronously during `prepaint` ([lines 381–412](crates/terminal_view/src/terminal_markdown.rs#L381-L412)) instead of `cx.background_spawn`; (c) fenced-only and clipped to raw grid-row height (`.overflow_hidden()`, drops rendered output if closing fence scrolls off-screen, no standalone inline `$...$`/display `$$...$$` reveal-on-caret or `InlineMathLayout` baseline alignment); (d) no embedded Wayland/PTY figure blocks or optional CAS/formal seams.
- [`crates/wayland_view/`](crates/wayland_view/src/wayland_view.rs#L20-L149) (`wayland_view.rs`, [`wayland_item.rs`](crates/wayland_view/src/wayland_item.rs#L27-L385), [`compositor.rs`](crates/wayland_view/src/compositor.rs#L1-L80), `GPL-3.0`, derived from `../emthin/emthin-android/src/wayland.rs` per [`EMTHIN_NOTICE.md`](crates/zed/android/EMTHIN_NOTICE.md)): Runs the embedded Wayland compositor on Android (and `SUZURI_EMBEDDED_WAYLAND`), rendering `wl_shm` frames via GPUI `img(ImageSource::Render(...))` with `bounds_tracker` → `compositor.configure(window_id, w, h)` and pointer/keyboard/IME forwarding. *Exact gap:* currently opens every mapped `xdg_toplevel` unconditionally as a new workspace tab (`workspace.add_item_to_active_pane`, [lines 98–104](crates/wayland_view/src/wayland_view.rs#L98-L104)) with no figure-slot binding (`app_id` glob), dormant `launch:` placeholder, or block-level embedding inside a math-terminal/document view.

---

## §3 Package Format, Isolation & Tiny-Seed Bootstrap Design

### §3.1 Canonical Tree Payload (`canonical_archive` + PAX + `.avm-pkg-meta.json`)
Termux packages reuse `avm_exec::builder::canonical_archive` (deterministic ustar + PAX `typeflag = b'x'` for paths `> 255`B or symlinks `> 100`B, sorted `path`/`linkpath` keys only, zeroed mtime/uid/gid, normalized `0700`/`0600`/`0777` modes). Each archive carries one reserved metadata entry `.avm-pkg-meta.json`:
- `schema`, `upstream_pkg`, `upstream_ver`, `copyright_relpath` (`share/doc/<pkg>/copyright`),
- `prefix_mode`: `Relocatable` | `Pinned("/data/data/app.suzuri/files/s/<dir>")`,
- `store_dirname`: canonical `<26-char-b32>-<name>` slot identifier,
- `dep_dirs`: exact list of direct dependency `<26-char-b32>-<dep>` directory names matching ELF `DT_RUNPATH` hops,
- `hooks`: allowlisted declarative post-install/remove actions,
- `files`: sorted relative paths, modes, and raw BLAKE3 digests.

`.avm-pkg-meta.json` is excluded from `s/<dir>/` extraction and saved under `<files>/share/avm/<dir>/meta.json` alongside its `FORMAT_V5` ML-DSA-65 manifest. Because the archive is uncompressed, `avm-cas` (`CHUNKER_PROFILE_FASTCDC_2020 = 2`: `8K/32K/128K`) deduplicates chunks before `GAVMPK02` zstd compression.

### §3.2 Per-Package Isolated Store Paths & Three-Tier Prefix Policy

```text
/data/data/app.suzuri/files/
├── s/
│   ├── 4k7z...9q2a-openssl/     {lib/libssl.so.3, lib/libcrypto.so.3, ...}
│   ├── 9m1x...3v8b-git/         {bin/git (RUNPATH: $ORIGIN/../lib:$ORIGIN/../../4k7z...9q2a-openssl/lib:...)}
│   └── ...                      (max shebang path ~70B << 127B limit)
├── profile -> deployments/gen-42/   (atomic generation switch via deploy.rs)
│   └── deployments/gen-42/      {bin/* -> ../../s/*/bin/*, share/*, etc/ssl/cert.pem, pkg}
└── etc/avm/installed.toml       (flock-guarded, atomic write: store dirs, refcounts, per-file BLAKE3)
```

1. **ELF `DT_RUNPATH` & Alignment (`avm-exec::elf_audit`):**
   - `ElfRole::Executable`: `PT_INTERP = "/system/bin/linker64"`, `e_entry != 0`, `min(p_align) >= 0x4000`, relative `$ORIGIN` entries only (`$ORIGIN/../lib` + `$ORIGIN/../../<dep-dir>/lib` per declared dependency).
   - `ElfRole::SharedLibrary`: `ET_DYN`, `min(p_align) >= 0x4000`, relative `$ORIGIN` entries only (`$ORIGIN` + `$ORIGIN/../../<dep-dir>/lib`).
   - Nested `libexec/<subpkg>/` binaries scale hop depth (`$ORIGIN/../../../<dep-dir>/lib`). Absolute `RPATH`/`RUNPATH` entries fail via `AuditError::AbsolutePath`.
2. **Text Placeholders (`@STORE_ROOT@` and `@SELF@`):**
   - Scripts, `#!` lines, `.pc` files, and configs embed `@STORE_ROOT@` (`/data/data/app.suzuri/files/s`) and `@SELF@` (`@STORE_ROOT@/<26-b32>-<name>`). `cmd_install` substitutes them cleanly on projection while store chunks retain `@STORE_ROOT@`/`@SELF@`.
3. **Honest `.rodata` Classification & Build-Time Merging:**
   - `.rodata` scanner in `elf_audit` rejects any `/data/data/com.termux` string (`AuditError::ContaminatedPrefix`), forbids binary patching of `.deb`s, and assigns `PrefixMode::Relocatable` (0 `/data/data/` strings) vs `PrefixMode::Pinned` (compile-time `.rodata` paths built for `app.suzuri`, failing closed if projected into a mismatched store root).
   - At build time, `build-chain` assembles a temporary per-package merged sysroot containing *only* that package's declared `dependencies` so Termux's `build.sh` compiles mostly automatically (~75–90%), while a thin linker wrapper translates linked `-l<dep>` libs into exact `$ORIGIN/../../<dep-dir>/lib` `DT_RUNPATH` entries and stages into `$out = @SELF@`. Remaining ~15–25% of recipes that probe a single flat plugin/data dir receive clean overrides (`XDG_DATA_DIRS`, `TERMINFO_DIRS`, etc.).

### §3.3 Retiring `apt`/`dpkg`, Declarative Hooks & `D24` Claims
- `apt`, `dpkg`, `libapt-pkg.so`, and `termux-tools` mirror scripts are retired; `avm-pkg` + `$PROFILE/bin/pkg` shim handles `install`, `remove`, `upgrade`, `search`, and `list-installed`.
- Debian `postinst`/`prerm` scripts are replaced by allowlisted native hooks (`ca_bundle_refresh`, `fc_cache`, `update_alternatives`, `terminfo_index`).
- Channel snapshots (`refs/android-aarch64/index.json` + `plan.lock`) are signed with [`avm-manifest/src/claim.rs`](../australVM/safestos/pkg/avm-manifest/src/claim.rs) (`D24` ML-DSA-65 claim gate) preventing unsigned listings and stale rollbacks.

### §3.4 Mobile Storage Layouts (`--layout=isolated` default vs `--layout=cached`)
- `--layout=isolated` (default): Streams & verifies chunks over static-HTTPS `PackRepo` directly into `files/s/<dir>/` (`0700`/`0600`), switches `files/profile` atomically via `deploy.rs`, and removes unreferenced `s/<dir>/` trees automatically via refcounts in `installed.toml`—delivering both Nix isolation/atomic rollbacks and zero 2x flash duplication.
- `--layout=cached`: Also keeps immutable `GAVMPK02` packs in `files/store/packs/` for offline re-hydration.

### §3.5 Full-Source Tiny-Seed Bootstrap (`stage0-posix` `hex0` → AOSP Bionic Sysroot)
- **Why `stage0-posix` instead of `MMC` + `mm0-c` for Stage 0:** `mm0-c` is ~2,500 lines of C that must itself be compiled by an existing C compiler, and neither `mm0-c` nor `MMC` compiles ISO C99 (`musl`, `busybox`, `gcc`, `clang`) directly. Starting from `stage0-posix`'s **357-byte `hex0` seed** yields a strictly smaller trusted computing base (auditable directly by hand in minutes), avoids custom Stage-0 tooling, and hands off cleanly to `avm-pkg`'s existing `tcc → musl → busybox` chain (`MMC` + `mm0-c` stays better suited for an optional track verifying `avm-pkg`'s on-device runtime auditor/verifier).
- **Three-stage zero-prebuilt-binary chain:**
  1. **Stage 0a (357-byte `hex0` → pure-source C99 bridge):** Bootstraps `stage0-posix` (`hex0 → hex1 → hex2 → M1 → M2-Planet → mescc-tools → tcc 0.9.27`) purely from audited text sources with zero prebuilt `tcc`, then drives `avm-pkg`'s `tcc → musl 1.2.5 → busybox 1.36.1` chain ([`scripts/pkg-bootstrap-chain`](../australVM/scripts/pkg-bootstrap-chain), retiring prebuilt host `cc`).
  2. **Stage 0b (Host cross-compiler from source):** `tcc + musl + busybox → gcc` (`gcc 4.7` → modern `gcc`) → **`llvm + clang + lld`** (`-DLLVM_TARGETS_TO_BUILD="AArch64;X86"`, `debug=0`).
  3. **Stage 0c (AOSP Bionic sysroot from open-source text — zero prebuilt Google NDK):**
     - Public AOSP Bionic headers + Linux kernel UAPI headers (plain source files).
     - Empty ELF API stub `.so`s (`libc.so`, `libm.so`, `libdl.so`, `libvulkan.so`, `liblog.so`, `libz.so`) generated deterministically from AOSP's open-source `*.map.txt` symbol version scripts via the bootstrapped `lld` (actual implementations come from `/system/lib64/` on the Android device).
     - `crtbegin_dynamic.o` / `crtend_android.o` compiled from AOSP's small CRT C/asm sources.
     - LLVM `compiler-rt`, `libunwind`, `libc++abi`, and `libc++` compiled from LLVM source using bootstrapped `clang`.
- **Pragmatic rollout:** Sprints 1–5 use a digest-pinned NDK sysroot as an explicitly tagged temporary Stage-0 input to bring up isolated `s/<dir>/` + `foot` on Waydroid quickly; **Sprint 6** swaps in Stage 0a–0c cleanly without altering downstream package recipes.

### §3.6 Optional Math-Capable Terminal & `mathed`-Style Live Mode (RaTeX + GPUI, Zero Typst)
Inspired by `../emthin/`'s `mathed`, Suzuri offers an **optional** math-capable terminal / interactive document mode built natively on **RaTeX + GPUI** rather than Typst:

1. **Engine Replacement (RaTeX + GPUI Instead of Typst):**
   - Keep `crates/math_render` (RaTeX → outline-only `<path>` SVG → GPUI `svg()` / `usvg`/`resvg`) as the sole math renderer — **zero Typst crates** (`mathed_mini`/`typst`) and zero CPU full-page PNG rasterization.
   - Share `markdown_live_preview`'s non-blocking `MathCache` (`cx.background_spawn`), `InlineMathLayout` (exact font ascent/descent baseline alignment), `fit_display_math`, `apply_math_line_styles` (dynamic multi-row clearance for fractions/matrices), and `math_source_fallback` (wavy underline + parser diagnostic tooltip) between WYSIWYG markdown notes and `terminal_view`, so identical LaTeX renders identically in both places without blocking `prepaint`.
2. **Strictly Optional Modes (`terminal.math_mode` in [`TerminalSettings`](crates/terminal/src/terminal_settings.rs#L21-L55)):**
   - `off` (default — classic zero-overhead terminal): raw PTY grid only, zero RaTeX parsing/rendering calls.
   - `overlay` (upgraded `terminal_markdown`): async `MathCache`, live `$...$` and `$$...$$` + fenced markdown in PTY output, baseline-aligned `InlineMathLayout`, and reveal-on-cursor-line when the cursor enters a formula or fence.
   - `mathed` (interactive `mathed`-inspired terminal/document pane built on GPUI `Editor` + `terminal_view` + `wayland_view`): treats continuous GPUI editor text + blocks as the layout authority (no Typst fixed-page PDF pagination), providing live reveal-on-caret inline/display math, LaTeX/ASCII math completions, and live embedded terminal/Wayland figures.
3. **Block-Level Embedded Terminal & Wayland Figures (Mandatory Line Break — Never Inline):**
   - Mirror [`../emthin/crates/emthin/src/docui/figures.rs`](../emthin/crates/emthin/src/docui/figures.rs) with a declarative figure directive / fenced block (`W`, `H`, optional `app_id` glob, optional `launch: "cmd"`) rendered as a GPUI `BlockProperties` (`BlockPlacement::Replace`) widget containing an embedded `WaylandView` or `TerminalView` child.
   - **Hard layout invariant:** Embedded Wayland windows (and embedded PTY figures) are **strictly block-level and always force a line break (never inline mid-line)** — preventing sub-line mobile windows and continuous inline reflow `xdg_toplevel.configure` churn. Only RaTeX math expressions (`$...$`) flow inline on the text baseline.
   - **Geometry flows document → GPUI block → `WaylandCompositor::configure(window_id, w, h)`** (never client → layout). Drag-edge resizing rewrites `(W, H)` in the buffer; dormant figures (no bound client) display a labelled placeholder card where tap/`Return` executes `launch:` inside `app.suzuri`'s isolated `avm-pkg` profile. Unclaimed Wayland toplevels continue opening in regular workspace tabs via `wayland_view`.
4. **Optional Derived-Output Kernel & Formal Seams:**
   - Mirroring [`../emthin/crates/emthin/src/docui/kernel.rs`](../emthin/crates/emthin/src/docui/kernel.rs), [`formals.rs`](../emthin/crates/emthin/src/docui/formals.rs), and [`semantic.rs`](../emthin/crates/emthin/src/docui/semantic.rs), optional CAS/notebook cells (`avm-pkg` Tier 2b: `python`+`sympy`, `pari`, `maxima`, `gnuplot`) and optional `\formal` (`logos unf`) checks communicate over a line-delimited JSON subprocess protocol.
   - Outputs render as generation-fenced derived GPUI `BlockPlacement::Below` blocks (never rewriting user source text), are triggered explicitly or opt-in, and become silent no-ops when optional binaries are absent.

---

## §4 End-to-End Architecture & Topology

```text
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ 1. Tiny-Seed Toolchain & Termux Recipes (GitHub)                        │
  │   - Stage 0a-0c: hex0 (357B) -> M2-Planet -> tcc -> musl -> gcc ->      │
  │     clang/lld + AOSP Bionic stubs/*.map.txt (NDK shortcut Sprints 1-5)  │
  │   - termux-packages fork + `termux2avm` -> `avm-eval` DAG `plan.json`   │
  └──────────────────────────────────┬──────────────────────────────────────┘
                                     ▼
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ 2. Free GitHub Actions Build Farm (`pkg-termux-avm.yml` ~ `pkg-chain`)  │
  │   - Per-package merged dep sysroot + $ORIGIN/../../<dep>/lib wrapper    │
  │   - `avm-pkg build-chain --hermetic` + `canonical_archive` (ustar+PAX)  │
  │   - `elf_audit` (min 16KiB, $ORIGIN, no com.termux) + `FORMAT_V5` ML-DSA│
  │   - `D24` `claim sign` + GitHub Actions `attest-build-provenance` (SLSA)│
  └──────────────────────────────────┬──────────────────────────────────────┘
                                     ▼ (PackRepo `s3://` SigV4 push + LSM covers)
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ 3. Cloudflare R2 Distribution Plane ($0 egress, 10 GB free tier)        │
  │   - `packs/L{0..3}/<blake3>.pack`, `covers/`, `manifests/`, `plan.lock` │
  │   - `D24` signed channel index + `.intoto.jsonl` Sigstore bundles       │
  └──────────────────────────────────┬──────────────────────────────────────┘
                                     ▼ (`PackRepo` static HTTPS `Range` pull)
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ 4. Device Runtime: Suzuri (`app.suzuri`, zero bundled bootstrap blob)   │
  │   - `/data/data/app.suzuri/files/s/<26-b32>-<name>/` (`0700`/`0600`)    │
  │   - `/data/data/app.suzuri/files/profile/` (atomic `deploy.rs` switch)  │
  │   - Native Bionic Wayland tabs (`foot`) + optional RaTeX+GPUI `mathed`  │
  │     math terminal (`terminal.math_mode`: live math + block PTY/Wayland) │
  └─────────────────────────────────────────────────────────────────────────┘
```

---

## §5 Phased Execution Roadmap (Sprints 1–6, with Optional Sprint 4b)

### Sprint 1 — Completing `avm-pkg` §11 & Isolated Store Projection (`../australVM/safestos/pkg/`)
- **Status (2026-12-12): tasks 1.1–1.4 implemented; crate tests green** — `avm-exec` 97 passed, `avm-manifest` 70 passed, `avm-cas` 37 passed, `avm-cli` 67 passed (`cargo test --offline`). The gates those tests do *not* establish (a real Tier 0–2 tree scan, two store roots, two runners) stay listed under §6 as not covered.
- **Task 1.1 (`avm-exec/src/elf_audit.rs` fixes & isolation audit):** Fix line 236 `max` → `min` `p_align`; split `ElfRole::Executable` vs `ElfRole::SharedLibrary`; accept multi-entry `$ORIGIN` `DT_RUNPATH` (`$ORIGIN/../lib:$ORIGIN/../../<dep-dir>/lib`); add `.rodata`/text/symlink scanner rejecting `/data/data/com.termux` and tagging `PrefixMode::Relocatable` vs `PrefixMode::Pinned`; parameterize `Target::AndroidAarch64` default store root.
- **Task 1.2 (`avm-exec/src/builder.rs` PAX + streaming + `.avm-pkg-meta.json`):** Add deterministic PAX (`typeflag = b'x'`, sorted `path`/`linkpath`) to lift the 100B symlink / 255B path caps; stream ustar encode/extract to disk; emit/parse `.avm-pkg-meta.json` (`dep_dirs`, `hooks`, `files`, `copyright_relpath`).
- **Task 1.3 (`avm-manifest` `FORMAT_V5` & `PackRepo` static HTTPS `Range`):** Add `FORMAT_V5` (`prefix_profile`, `prefix_mode`, ML-DSA-65) while keeping `FORMAT_V4` verifiable; add unauthenticated static HTTPS `Range` read support to `avm-cas/src/pack_repo.rs` for public R2 buckets.
- **Task 1.4 (`avm-cli/src/main.rs` isolated `install`/`remove`/`upgrade` + `profile/`):** Upgrade `cmd_install` (`main.rs:570-671`) to pull transitive closures via `avm-eval` + `PackRepo`, verify `--allow-signer` + `D24` claim + `PrefixMode`, unpack into `s/<26-b32>-<name>/` (`0700`/`0600`) expanding `@STORE_ROOT@`/`@SELF@`, switch `profile/` generations atomically via `deploy.rs`, run allowlisted hooks, and update `<files>/etc/avm/installed.toml` (refcounts + per-file BLAKE3 under `flock` + atomic rename).

### Sprint 2 — `termux2avm`, Per-Package Build Sysroot & Staged Tiers
- **Task 2.1 (`termux2avm` translator):** Parse `termux-packages` `build.sh` and `*.subpackage.sh` into deterministic `avm-eval` `plan.json` (`builder_symbol: "stdenv.build"`) + stage scripts `<scripts>/<name>.sh`.
- **Task 2.2 (Isolated build sysroot & `$ORIGIN` linker wrapper):** Inside `avm-pkg build-chain`, stage a per-package temporary merged sysroot of declared `dependencies`, wrap clang/ld with `-Wl,--enable-new-dtags -Wl,-z,max-page-size=16384` + `-Wl,-rpath=\$ORIGIN/...` resolving each linked `-l<dep>` to `../../<dep-dir>/lib`, rewrite `@STORE_ROOT@`/`@SELF@`, and run Task 1.1 fail-closed audit before `BuildStore::put_output`. Track the ~15–25% of recipes needing `XDG_DATA_DIRS`/`TERMINFO_DIRS` overrides for non-flat plugins.
- **Task 2.3 (Staged `aarch64` tiers):** Tier 0 Bootstrap (~15 pkgs, <30 MB); Tier 1 IDE + Wayland (~40 pkgs, <150 MB: `foot`, `wayland`, `libxkbcommon`, `fontconfig`, `git`, `ripgrep`, `curl`); Tier 2 Dev Toolchains & LSPs (~60 pkgs, <1.5 GB: `clang`/`llvm`, `rust` + `rust-analyzer`, `python`, `cmake`, `ninja`, `nodejs`) + optional **Tier 2b Math & CAS** (`python`+`sympy`, `pari`, `maxima`, `gnuplot`) for users enabling the optional math terminal; Tier 3 Optional Full (~8–12 GB raw).

### Sprint 3 — Free GitHub Actions Build Farm, Cloudflare R2 & Dual Provenance
- **Task 3.1 (`.github/workflows/pkg-termux-avm.yml` modeled on `pkg-chain.yml`):** Reuse `pkg-chain.yml`'s AppArmor `unprivileged_userns` setup, strip runner bloat (~40–45 GB free SSD on `ubuntu-latest`), run matrix waves, upload `GAVMPK02` packs via `s3://` SigV4 to R2, and run LSM cover compaction (`L0..L3`).
- **Task 3.2 (Signing + `D24` + Sigstore SLSA):** Sign `FORMAT_V5` manifests with ML-DSA-65, sign channel snapshots with `avm-pkg claim sign` (`D24`), and emit `actions/attest-build-provenance` `.intoto.jsonl` bundles.
- **Task 3.3 (Two-runner reproducibility gate):** Mirror `pkg-chain.yml` + `scripts/pkg-chain-report-check` across two clean runners (`--no-cache`, distinct work roots) and fail if Tier-0 `tree_digest` or `stored_digest` differ.

### Sprint 4 — Suzuri Android Integration (`app.suzuri`, Zero-Blob APK, Waydroid Verification)
- **Task 4.1 (`app.suzuri` manifest & authority fix):** Set `package="app.suzuri"` and `android:authorities="app.suzuri.documents"` in [`AndroidManifest.xml`](crates/zed/android/AndroidManifest.xml#L16-L60), and update [`script/package-apk`](script/package-apk#L242-L245) to rewrite `android:authorities` under `--package`.
- **Task 4.2 (Cross-compile `avm-pkg` for `aarch64-linux-android` & update environment):** Compile `avm-cli` for `aarch64-linux-android`; update [`suzuri_android.rs`](crates/suzuri_android/src/suzuri_android.rs#L114-L156) so `PATH`, `XDG_DATA_DIRS`, `TERMINFO_DIRS`, and `SSL_CERT_FILE` point to `/data/data/app.suzuri/files/profile/...`.
- **Task 4.3 (Zero-blob first-launch bootstrap & `pkg` shim):** Replace `assets/termux/bootstrap.zip` extraction in [`TermuxBootstrap.java`](crates/zed/android/java/app/suzuri/TermuxBootstrap.java) with R2 static-HTTPS hydration via `avm-pkg install --layout=isolated --allow-signer <pubkey>` + `avm-pkg claim verify`, install `$PROFILE/bin/pkg`, and update [`TERMUX_NOTICE.md`](crates/zed/android/TERMUX_NOTICE.md).
- **Task 4.4 (Live Waydroid verification):** Install `app.suzuri` alongside upstream `com.termux` on Waydroid, bootstrap Tier 0 from R2, run `pkg install foot`, and verify `foot` renders inside a Suzuri Wayland tab with working touch/IME/clipboard/selection handles.

### Sprint 4b — Optional `mathed`-Style Math Terminal & Block-Level Figures (RaTeX + GPUI)
- **Task 4b.1 (Shared async RaTeX + GPUI math pipeline & `terminal.math_mode` setting):** Extract/share `MathCache` (`cx.background_spawn`), `InlineMathLayout`, `fit_display_math`, and `math_source_fallback` between [`markdown_live_preview`](crates/markdown_live_preview/src/markdown_live_preview.rs#L3087-L3318) and [`terminal_view`](crates/terminal_view/src/terminal_markdown.rs#L381-L412); remove synchronous `render_to_svg` calls from `prepaint`; add `math_mode` (`off` | `overlay` | `mathed`, default `off`) to [`TerminalSettings`](crates/terminal/src/terminal_settings.rs#L21-L55). — *Partly done (2026-12-12): `terminal.math_mode` exists (`off` default, in `default.json`) and gates the overlay so `off` reads no rows at all; `terminal_markdown` now typesets through a `Pending`/`Ready`/`Failed` cache filled by `cx.background_spawn`, so no `render_to_svg` runs during `prepaint`, and a formula draws its source until the image lands (`terminal_view` 6 tests pass, incl. one for the async path). `mathed` currently behaves as `overlay` — the row-level math scanning, `InlineMathLayout` baseline alignment and `math_source_fallback` sharing with `markdown_live_preview` belong to 4b.2.*
- **Task 4b.2 (Live inline/display math, reveal-on-caret & completions in math terminal):** Render `$...$` and `$$...$$` cleanly in `overlay` and `mathed` modes with `InlineMathLayout` baseline alignment, `apply_math_line_styles` clearance, reveal-on-caret/cursor-line editing, diagnostic fallbacks on partial/invalid LaTeX, and math completions (zero Typst). — *Partly done (2026-12-12): `mathed` now scans plain rows for `$...$` and `$$...$$` (escaped delimiters, shell prompts (`$ ls`) and prices (`cost $5 and $6`) are left as text) and draws each formula over the cells its source occupied. Inline formulas are shifted by their own depth onto the row's text baseline, computed from `TextSystem` ascent/descent; display formulas are centered in their row. A formula wider than its source is scaled down to the span instead of painting over the cells after it, and the async cache shows the source until the image lands. The cursor's row is skipped (reveal-on-caret), as are rows of a fenced block. A live Waydroid run confirmed the behavior on device: `inline: $a^2+b^2=c^2$ end` drew the superscript polynomial, `$$\frac{a}{b} = \sqrt{c}$$` drew the stacked fraction and root, and the row under the caret stayed raw LaTeX. Later that day: `overlay` mode now reads inline math out of plain rows too (`visible_inline_math`), while display math there stays raw because it wants a whole line; a formula whose LaTeX fails draws its source in the theme's error color with a wavy underline (`MathEntry::Failed` through `source_fallback`) instead of plain muted text; and rows grow for tall formulas. `row_growth` measures each finished formula against the line, and `RowTops` gives every screen row a box height and position. The extra height is taken from the rows above, so rows below a grown formula keep their place and the bottom of the terminal stays anchored where the grid puts it (the top row clips by the total growth). Text runs, background rects, block glyphs, the cursor and IME box, selection handles, selection/search highlights, fenced overlays and the block below the cursor are all placed through `RowTops`, and pointer positions are mapped back onto the uniform grid with `RowTops::uniform_y` before the terminal core turns them into cells. `terminal_view` 16 `terminal_markdown` tests (growth geometry, the inverse mapping, the failed-render state) and all 119 crate tests pass, clippy is clean. A live Waydroid run on the repackaged APK (`terminal.math_mode = "mathed"`) confirmed the geometry on device: `echo "\$\$\frac{\frac{a}{b}}{\frac{c}{d}} = \frac{x}{y}\$\$"` drew the nested fraction at its natural two-row height with the prompt and `marker below` rows still in their grid places below it, `echo "inline $\frac{a}{b}$ done"` kept the fraction on its row's baseline, and `echo "bad $\notacommand{x}$ end"` drew the source in the error color under a wavy underline. A long-press there opens the tab context menu, so pointer hit-testing on a grown row was not exercised on device; the inverse mapping is covered by the `uniform_y` unit test only. Still open: content taller than a fenced block still clips (growth covers plain rows only), math completions, and a device check of selection and hit-testing on grown rows.*
- **Task 4b.3 (Block-level `WaylandView` & `TerminalView` figure embedding):** Extend [`crates/wayland_view`](crates/wayland_view/src/wayland_view.rs#L20-L149) with optional figure-slot routing (`app_id` glob match → embed inside a `BlockProperties` slot; unmatched clients → normal workspace tab), enforce mandatory line breaks on all Wayland/PTY figures (strictly block-level, never inline), draw dormant `launch:` placeholder cards spawning commands inside `app.suzuri`'s `avm-pkg` profile, and wire drag-edge resize → document `(W, H)` update → [`WaylandCompositor::configure`](crates/wayland_view/src/wayland_item.rs#L329-L332).
- **Task 4b.4 (Optional CAS kernel & `\formal` derived-output blocks):** Add opt-in line-delimited JSON subprocess seams (matching `../emthin/crates/emthin/src/docui/{kernel,formals}.rs`) targeting `avm-pkg` Tier 2b math/CAS tools and optional `logos unf` checks, displaying generation-fenced results in `BlockPlacement::Below` blocks without mutating source text or erroring when binaries are absent.
- **Task 4b.5 (Host GPUI tests & Waydroid live verification):** Add unit/visual tests in [`terminal_markdown.rs`](crates/terminal_view/src/terminal_markdown.rs), `wayland_view`, and `run_math_rendering_visual_tests` ([`visual_test_runner.rs`](crates/zed/src/visual_test_runner.rs#L4360)) covering `off`-mode zero-overhead isolation, async RaTeX rendering, reveal-on-caret, and block-level Wayland figure reconfigure; verify live on Waydroid with `app.suzuri` + `foot` + optional `mathed` terminal session.

### Sprint 5 — Reproducible Suzuri APK & F-Droid Publishing
- **Task 5.1 (Deterministic [`script/package-apk`](script/package-apk)):** Sort `.class` inputs at line 269 (`LC_ALL=C sort`) before `d8`; replace `jar --update` timestamps at lines 249 and 272 with fixed `SOURCE_DATE_EPOCH` + sorted zip entries before `zipalign`; normalize `res_dir` mtimes before `aapt2 compile`. — *Done (2026-12-12): `SOURCE_DATE_EPOCH` defaults to HEAD's commit time, resources are touched to it, `d8` inputs are `LC_ALL=C` sorted, and the archive is rebuilt (name order, one timestamp, storage method preserved) before `zipalign`. Two builds of one commit produced the same SHA-256 (`ad3736af…`); a cross-machine comparison has not been run.*
- **Task 5.2 (Deterministic `libsuzuri.so` on free CI):** Build with `--remap-path-prefix`, `-ffile-prefix-map`, `SOURCE_DATE_EPOCH`, `CARGO_INCREMENTAL=0`, `--locked`, and `CARGO_PROFILE_RELEASE_DEBUG=0` (<6 GB `target/`, <16 GB peak RSS after runner cleanup) in a digest-pinned build container.
- **Task 5.3 (Two-runner APK check + `apksigcopier` + Sigstore):** Verify identical unsigned APK SHA-256 across two `ubuntu-latest` jobs, sign with `SUZURI_RELEASE_KEYSTORE`, verify `apksigcopier`, and attach `actions/attest-build-provenance`.
- **Task 5.4 (F-Droid publication):** Phase A: static self-hosted F-Droid repo on R2 / GitHub Pages; Phase B: official `fdroiddata` `metadata/app.suzuri.yml` using `Binaries:` + reproducible build recipe + audited open-source `NotoColorEmoji.ttf`.

### Sprint 6 — Full-Source Tiny-Seed `stage0-posix` Android Toolchain Bootstrap
- **Task 6.1 (Pure-source C99 seed `stage0-posix` → `tcc`):** Bootstrap `hex0` (357-byte auditable binary) → `hex1 → hex2 → M1 → M2-Planet → mescc-tools → tcc 0.9.27` → `musl 1.2.5` → `busybox 1.36.1` from audited text sources inside `scripts/pkg-bootstrap-chain`, retiring any prebuilt `tcc` or host `cc`.
- **Task 6.2 (`gcc` → `llvm`/`clang`/`lld` matrix chain):** Build `gcc` → `llvm`/`clang`/`lld` (`-DLLVM_TARGETS_TO_BUILD="AArch64;X86"`, `debug=0`) across chained 6h free GitHub Actions jobs, caching intermediate outputs in R2 `avm-cas` (`GAVMPK02`).
- **Task 6.3 (AOSP Bionic sysroot from open-source inputs):** Compile `crtbegin_dynamic.o`/`crtend_android.o`, generate API stub `.so`s from AOSP `*.map.txt` via bootstrapped `lld`, build LLVM `compiler-rt`/`libunwind`/`libc++` with bootstrapped `clang`, retire Sprint 2's temporary NDK input, and rebuild Tier 0–2 cleanly.
- **Task 6.4 (Optional runtime-verifier hardening via `MMC` + `mm0-c`):** Independently from the C toolchain bootstrap, optionally re-implement and formally verify security-critical on-device `avm-pkg` checks (`elf_audit` bounds or manifest signature verification) in `MMC` with `.mmb` proofs checked by `mm0-c`.

---

## §6 Falsifiable Acceptance Gates

| ID | Gate | Command / Evidence | Status |
|---|---|---|---|
| **G1** | Zero `com.termux` contamination | Tree-wide `.rodata`, script, symlink, and manifest scan in `elf_audit` finds 0 occurrences of `/data/data/com.termux` across Tier 0–2 | *Fails on current inputs* (2026-12-12): the Tier 0 bootstrap the APK ships is Termux's own build — 325 of its 326 ELFs name `/data/data/com.termux/files/usr/lib`. `libsuzuri.so` no longer does: the payload's only occurrence came from `openssl-probe` 0.2.1, which hardcodes Termux's certificate path for Android, and it is now replaced by [`crates/openssl_probe`](crates/openssl_probe/openssl_probe.rs). The rebuilt `libsuzuri.so` has zero `/data/data/` strings, and `avm-pkg audit --report` reports `prefix_mode: relocatable`, `p_align: 0x4000`, no rpath/runpath, verdict `ok`. The APK has been repackaged (`target/suzuri-sideload.apk`, 2026-12-12) and the `lib/arm64-v8a/libsuzuri.so` extracted from it also has 0 `com.termux` and 0 `/data/data/` strings and audits `verdict: ok`, so our own payload is clean; what still contaminates the tree is the bundled Termux bootstrap. A Tier 0–2 tree produced by `avm-pkg build-chain` under `app.suzuri` is *not covered* |
| **G2** | Android ELF & min-`p_align` audit | `elf_audit` across all Tier 0–1 `Executable` & `SharedLibrary` ELFs confirms `min(p_align) >= 0x4000`, `PT_INTERP=/system/bin/linker64`, relative `$ORIGIN` `DT_RUNPATH` only | Partly covered (2026-12-12): `avm-pkg audit --report` over all 326 ELFs of the Tier 0 bootstrap tree that ships in the APK — `min(p_align)` is `0x4000` in 326/326, all 206 executables name `/system/bin/linker64`, all 120 shared libraries are `ET_DYN` with no interpreter. The `$ORIGIN` half *fails*: 325/326 carry an absolute `/data/data/com.termux/files/usr/lib` `DT_RUNPATH` (they are Termux's own build, not ours). `libsuzuri.so` is `p_align=0x4000` with no `DT_RUNPATH`, both as built and as extracted from the repackaged APK. A tree built by `avm-pkg build-chain` is *not covered* |
| **G3** | Honest `PrefixMode` & placeholder projection | `Relocatable` cells project cleanly to two store roots (`@STORE_ROOT@`/`@SELF@` expanded, stored chunks unchanged); `Pinned` cells refuse mismatching roots fail-closed | *not covered* |
| **G4** | Bit-for-bit reproducibility (`canonical_archive` + APK) | Dual independent runners / work roots match `tree_digest` + `stored_digest` for Tier 0 and produce byte-identical unsigned APKs + clean `apksigcopier` match | APK half covered (2026-12-12): two builds of one commit on one host are byte-identical `ad3736af…`; Tier 0–2 `tree_digest`/`stored_digest` across two runners and `apksigcopier` are *not covered* |
| **G5** | Dual cryptographic provenance | `avm-pkg install --allow-signer` & `avm-pkg claim verify` (`D24`) reject tampered chunks/unknown keys/stale epochs; `gh attestation verify` passes on APK & R2 bundles | *not covered* |
| **G6** | Free CI & R2 resource envelope | Clean APK + Tier 0–2 + chained Stage-0 compiler builds fit free `ubuntu-latest` (<16 GB RSS, <45 GB disk, <6h/job) and R2 10 GB free tier (≥80% FastCDC dedup) | *not covered* |
| **G7** | Side-by-side Waydroid verification | `app.suzuri` installs alongside `com.termux` on Waydroid without conflict; first-launch R2 bootstrap + `pkg install foot` renders cleanly in a Suzuri Wayland tab | *not covered* |
| **G8** | Zero-blob F-Droid APK audit | Release APK contains no `assets/termux/bootstrap.zip`; `aapt2 dump badging` confirms `package: name='app.suzuri'`, `targetSdkVersion:'28'`, and `app.suzuri.documents` | *not covered* |
| **G9** | Per-package isolation & shebang bounds | Two packages in one `app.suzuri` profile simultaneously link `s/<h1>-libfoo/lib/` and `s/<h2>-libfoo/lib/` via `$ORIGIN/../../<dep>/lib`; all projected `#!` lines ≤ 127B | *not covered* |
| **G10** | Tiny-seed full-source bootstrap | Stage 0a→0c builds from 357-byte `hex0` → `M2-Planet` → `tcc` → `clang`/`lld` + AOSP Bionic stubs + Tier 0 with **zero** prebuilt NDK or prebuilt `tcc`, matching `tree_digest`s across two clean runners | *not covered* |
| **G11** | Optional RaTeX + GPUI math terminal & WYSIWYG parity | `terminal.math_mode = off` performs 0 RaTeX calls; `overlay`/`mathed` renders inline `$...$` and display `$$...$$` asynchronously via `math_render` (0 Typst crates in `Cargo.lock`), baseline-aligns inline math, reveals raw LaTeX on caret/cursor entry, shows diagnostic fallback on malformed input, and passes `visual_test_runner` math tests | *Partly covered* (2026-12-12): `mathed` renders `$...$`/`$$...$$` in plain rows asynchronously and baseline-aligns inline formulas; the cursor row keeps its source. Live Waydroid run on the repackaged APK with `terminal.math_mode = "mathed"` rendered `inline: $a^2+b^2=c^2$ end` as `a² + b² = c²`, `$$\frac{a}{b} = \sqrt{c}$$` as the stacked fraction and root, and kept `echo $q^2$ draft` raw while the caret sat on that row; a fenced ```` ```markdown ```` block also rendered (bold heading and text) but only after roughly ten seconds, so the async path is slow on device. `overlay` mode now scans plain rows for inline math, malformed LaTeX draws in the error color with a wavy underline, rows grew to a nested fraction's full height on device, and no `visual_test_runner` math test has run |
| **G12** | Block-level Wayland/PTY figure embedding & Waydroid run | Embedded Wayland (`foot`/client) and PTY figures render strictly as block-level slots (mandatory line break, never inline), dormant `launch:` spawns inside `app.suzuri`'s `avm-pkg` profile, document `(W, H)` edits drive `WaylandCompositor::configure`, and live Waydroid run confirms touch/IME/clipboard + live math + embedded Wayland figure rendering | *not covered* |

---

## §7 Risks, Licensing & Honest Boundaries

- **Smallest seed vs formal verification (`stage0-posix` vs `mm0-c`):** `hex0` (357B) gives the minimal hand-auditable TCB for bootstrapping `M2-Planet → tcc → musl → gcc → clang`; because `mm0-c` verifies `.mmb` proofs rather than compiling ISO C99, compiling `mm0-c` itself with a host C compiler just to verify Stage 0 adds TCB weight without verifying downstream GCC/LLVM builds. Instead, `MMC` + `mm0-c` belongs cleanly on optional security-critical runtime gates (`elf_audit`, manifest checking).
- **Per-package store path friction (~15–25% override rate):** Because binaries live in isolated `s/<dir>/` trees instead of one flat `$PREFIX`, packages that probe only `$ORIGIN/../lib/<plugins>` or `$PREFIX/share/...` need wrapper overrides (`XDG_DATA_DIRS`, `TERMINFO_DIRS`, `SSL_CERT_FILE`, etc.). `profile/` symlinks and `dep_dirs` cover the rest cleanly.
- **Chained `gcc` + `llvm/clang/lld` builds on free CI:** Expect ~2–4 hours total across chained <6h jobs on 4-vCPU runners once; after caching outputs in `avm-cas` on R2, normal package waves take minutes with `CARGO_PROFILE_RELEASE_DEBUG=0` and `-DLLVM_TARGETS_TO_BUILD="AArch64;X86"`.
- **Deeply prefix-baking tools (`python`, `clang`, `perl`, `fontconfig`):** Even inside `s/<dir>/`, tools that compile paths into `.rodata` stay tagged `PrefixMode::Pinned` for `app.suzuri`'s store root rather than falsely claiming universal relocatability.
- **Licensing & F-Droid compliance:** Termux-derived glue ([`TERMUX_NOTICE.md`](crates/zed/android/TERMUX_NOTICE.md)), `emthin`-derived Wayland glue ([`EMTHIN_NOTICE.md`](crates/zed/android/EMTHIN_NOTICE.md); `crates/wayland_view` `GPL-3.0`), `math_render`/`markdown_live_preview`/`terminal_view` (`GPL-3.0-or-later`), and GPL-3.0 `avm-pkg` packages match Suzuri's `GPL-3.0-or-later` app crates ([`LICENSE-GPL`](LICENSE-GPL)), while Apache-2.0 crates (`gpui`, `gpui_android`, `util`) stay GPL-free and RaTeX-free; every package keeps `share/doc/<pkg>/copyright`; bundled `NotoColorEmoji.ttf` must trace to open-source buildable upstream inputs, and zero Typst binaries/crates enter the APK.
- **RaTeX (KaTeX subset) vs full Typst pagination:** RaTeX renders KaTeX-compatible LaTeX math natively via `math_render` + GPUI without Typst compiler bloat, while GPUI `Editor` + `BlockProperties` delivers continuous mobile-friendly scroll rather than Typst's fixed-page PDF pagination; full Typst scripting/pagination is deliberately out of scope.
- **Block-only Wayland surfaces & opt-in kernel execution:** Embedded Wayland windows always force a line break (strictly block-level, never inline mid-line) to avoid mobile sub-line configure loops; CAS/kernel and `\formal` cells run only on explicit user trigger (never automatically on untrusted files) and silently no-op if optional binaries are absent.
- **`../graft` checkout sync caveat (`PLAN_avm_pkg.md`):** Standalone `avm-cas` `GAVMPK02` packs, LSM covers, `Deploy`, `PackRepo`, `D24` claims, and S3/static-HTTPS R2 transport work independently of `../graft`, keeping Sprints 1–6 unblocked.

---

## §8 Cross-Plan Compatibility Contract (`PLAN_avm_pkg.md`, `PLAN_umbrella_production.md` & `plan_lfi.md`)

1. **[`../australVM/PLAN_avm_pkg.md`](../australVM/PLAN_avm_pkg.md) (§10–§11 — Packaging, CAS & Signing Plane):**
   Owns `avm-manifest` (`FORMAT_V4` ML-DSA-65 FIPS 204; `FORMAT_V5` adds §11's `prefix_profile` + `prefix_mode`; legacy v1–v3 Ed25519 refused at verify), `avm-cas` (`GAVMPK02` packs, LSM covers, `PackRepo`, `Deployment`), `avm-exec` (`canonical_archive`, `elf_audit`, `loader`), and `pkg-bootstrap-chain`.
2. **[`../australVM/PLAN_umbrella_production.md`](../australVM/PLAN_umbrella_production.md) (§1.1, §2.7, `U25`/`U26` — Host Orchestration & Prefix Seam):**
   Owns host `umbrella` orchestration, `avm-adapter-rt` (`libc`-only), `D24` bundle claim alignment, `U25`'s `$ORIGIN`/relocatable prefix discipline (`scripts/install-umbrella --prefix`), and `scripts/check-lockfiles` guarding `safestos/pkg` alongside `umbrella`/`fuzz`/`safestos/adapter-rt`. `safestos/pkg` stays Cranelift-free, and [`../australVM/PLAN_umbrella_bend.md`](../australVM/PLAN_umbrella_bend.md) remains paused/out of scope.
3. **[`../australVM/plan_lfi.md`](../australVM/plan_lfi.md) (§2c, L4/L7 — Untrusted `.avm` Cell Confinement):**
   Owns untrusted Austral CPS and LFI-sandboxed Rust+`cap-std` `.avm` cell confinement (`load_with_bti` `LFI-4002`, `lfi-verify` `LFI-4003`, `cps_worker` / Android `OpenShellSandboxService` FD-only sealed `memfd` with zero app-data path access). Strictly complementary to this plan's native Bionic userland store (`files/s/<26-b32>-<name>/`): both consume the same `avm-manifest` ML-DSA-65 + `GAVMPK02` + `PackRepo` transport without relaxing either admission boundary, and any untrusted CAS/notebook auto-execution must stay under `plan_lfi.md` confinement.
4. **Shared Cross-Plan Invariants:**
   - **Single signing identity:** `avm-manifest` `FORMAT_V4`/`FORMAT_V5` ML-DSA-65 + `--allow-signer` + `D24` freshness claims (never a second signing format).
   - **Zero absolute `RPATH`/`RUNPATH`:** Strictly relative `$ORIGIN` paths everywhere (`U25` host prefix + `avm-pkg` §11 + Suzuri `s/<dir>/`), while `safestos/pkg` remains completely GUI-free and RaTeX-free.
   - **Totality & verification discipline:** Austral package recipes use `fold`-only structural totality (`--pkg-totality=true`), `stage0-posix` (`357-byte hex0`) anchors Sprint 6's C/C++ toolchain bootstrap (`MMC` + `mm0-c` kept optional for runtime verifier hardening), and every gate obeys the honesty rule (never marking unrun or host-infeasible device checks as passing).
