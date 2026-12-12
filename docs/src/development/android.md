---
title: Android
description: "Where the Android/APK build of Suzuri stands, and how to package one."
---

# Android

The Android port is at its first working milestone. **Packaging works, GPUI has
an Android platform backend, `crates/zed` cross-compiles, and `crates/suzuri_android`
builds a `libsuzuri.so` that starts the real editor: the window is created, the
workspace renders its first frame, and no panic is hit on launch. The APK also
ships the Java that the soft keyboard and TLS verification need.** This page
records how that works and what is still missing.

## Packaging

`script/package-apk` builds a signed APK without Gradle, taking a cross-compiled
native library and the host app in `crates/zed/android`:

```sh
./script/package-apk --so target/aarch64-linux-android/release/libsuzuri.so
```

It validates the input, links `crates/zed/android/AndroidManifest.xml` and its
resources with `aapt2`, compiles `crates/zed/android/java` into `classes.dex`
with `javac` and `d8`, adds the dex and the library under `lib/<abi>/`, aligns it
with `zipalign`, and signs it with `apksigner` — a generated debug keystore, or a
release certificate via `SUZURI_RELEASE_KEYSTORE` and friends. `--help` lists
every option and environment variable.

The host activity is `app.suzuri.SuzuriActivity`, a subclass of
`android.app.NativeActivity` (see below), so the application declares
`android:hasCode="true"`. `android.app.lib_name` in the manifest is `suzuri`,
which must stay in step with the `cdylib` name of the Android entry crate. The
activity name is fully qualified so that `--package` only renames the app id.

A debug library is far too large to install casually, so strip it first:

```sh
llvm-strip /path/to/libsuzuri.so
```

`waydroid app install` while the app is running leaves the old library mapped and
the next launch reuses that stale process (the package manager also refuses to
uninstall it in that state). Installing under a fresh `--package` name is the
quickest way to get a clean process for a verification run.

Requirements: an Android SDK with build-tools and a platform (for `android.jar`),
a JDK (`JAVA_HOME`, for `javac`/`keytool`/`jar`), and `ANDROID_SDK_ROOT`; `d8`
comes from build-tools. On a host whose
architecture cannot execute the SDK's own x86_64 binaries, point
`ANDROID_TOOLCHAIN_BIN` at wrapper executables so `aapt2` and `zipalign` are
found there first.

`versionCode` is the numeric version flattened (`1.32.0` → `13200`), because
Android requires it to increase monotonically; the release channel only affects
`versionName`.

### Flavors

`--flavor` selects the application id, and the application id is also the app's
data directory and therefore the Termux prefix:

| `--flavor` | app id | prefix | packages |
| --- | --- | --- | --- |
| `sideload` (default) | `com.termux` | `/data/data/com.termux/files/usr` | Termux's own, including the `linux.airma.de` mirror |
| `fdroid` | `app.suzuri` | `/data/data/app.suzuri/files/usr` | none yet; needs packages built for that prefix |

The default flavor deliberately keeps Termux's application id, so the APK
installs as a replacement for Termux, shares its data directory, and runs the
signed upstream packages unchanged. F-Droid requires a distinct application id
and rejects forks that reuse the original one, so the store build is
`app.suzuri`: it installs side by side with Termux but cannot run `com.termux`
packages, because every deb payload is an absolute
`/data/data/com.termux/files/usr/...` path. For that reason the `fdroid` flavor
writes a `sources.list` with no repository enabled, and bundling the upstream
bootstrap prints a warning (its binaries carry the `com.termux` prefix in their
runpaths). Converting packages to the `app.suzuri` prefix is
`PLAN_termux_avm_pkg.md`.

The flavor also makes the SAF provider authority follow the app id
(`<app id>.documents`), so two installed builds do not compete for one
`com.termux.documents` provider, and it names the default output file
(`suzuri-fdroid_<version>_<abi>.apk`). `--package` still overrides the app id
for a one-off test install.

## The platform backend

`crates/gpui_android` implements this workspace's `gpui::Platform` and
`PlatformWindow` traits on the NDK, next to `gpui_ios`. `gpui_platform::current_platform`
now dispatches to it for `target_os = "android"`.

It is written against the real trait surface rather than ported
from [gpui-mobile](https://github.com/itsbalamurali/gpui-mobile). gpui-mobile
declares its own `Pixels`, `Size`, `Point`, `Bounds` and event types inside the
Android module — its own documentation says to "replace the stub section with
`use gpui::*`" when building inside a full workspace — so it has never been
compiled against a real `gpui` and cannot be dropped in. It remains a useful
design reference.

What the crate does:

- `ALooper` run loop on the `android_main` thread, with foreground work queued
  onto it and background work on a small thread pool, so GPUI's executors work
  unchanged. Frame delivery is paced by an `AChoreographer` vsync thread and
  `FramePacer` so animations and flings match the display refresh rate instead
  of spinning under `Mailbox` presentation.
- Surface lifecycle across activity recreation: the renderer is created once and
  `WgpuRenderer::unconfigure_surface`/`replace_surface` move it between native
  windows, keeping the device, pipelines, and glyph atlas.
- Touch input for every pointer with monotonic `TouchId` allocation so reused
  NDK pointer IDs never collide, which GPUI recognizes into taps, scrolls, long
  presses, and drags. `Platform::gestures()` supplies `ScrollPhysics::android()`
  so post-release momentum follows AOSP's `OverScroller` friction spline.
  `MotionEvent` coordinates are device pixels, so they are divided by the
  window's scale factor before they reach GPUI's logical layout; without that,
  hit testing lands on the wrong element on every scaled display. Hardware key
  events carry modifier and capslock state, and the system back action goes
  through `set_back_handler`/`set_back_enabled`.
- Window resize, safe-area/IME inset hooks, appearance from the night-mode
  configuration, and frame requests paced by the activity.

The editor's own window never goes through the embedded compositor: `AndroidWindow`
creates a `wgpu` surface from the activity's `ANativeWindow`, so frames are
presented to SurfaceFlinger by the app itself. `crates/wayland_view` exists only for
GUI apps started from the terminal. Its socket is bound at startup so that
`$WAYLAND_DISPLAY` resolves, but the compositor thread blocks until a client
connects and blocks again after the last one disconnects, so an idle editor costs no
wakeups or frames.

`cargo check -p gpui_android --target aarch64-linux-android` passes, as does
clippy for the crate. `gpui` and `gpui_wgpu` already build for that target, so no
renderer or geometry work was needed to reach this point.

`crates/suzuri_android` is the entry crate: a `cdylib` named `suzuri` exporting
the `android_main` that `android-activity` calls. It does only what the native
activity owns and hands the rest to `crates/zed`:

- a file logger and panic hook under `app.internal_data_path()`. `logcat`
  works over `adb` (the shell user is in the `log` group) but is lossy across
  relaunches, while the file survives and is where a crash is read from;
  building with `SUZURI_ANDROID_LOG_ADDR=host:port` mirrors the same lines over
  TCP for a host listener during a session. The hook aborts the process: Android
  would otherwise reuse the half-dropped activity state on the next launch, and
  every callback after that is ignored.
- `HOME` set to that same private directory, which is how the paths crate finds
  writable config, data, state and cache directories (see below).
- the soft keyboard handler for GPUI, the native methods the Java
  `InputConnection` calls (which queue edits for the run loop), and the
  clipboard bridge described below.
- `gpui_android::install_app`, then `zed_app::android_main_entry()`, which runs
  the same startup the desktop binary runs.

`crates/zed` is a library (`zed_app`) plus a thin `zed` binary, so the desktop and
Android entry points share one startup path rather than a copy of it.

Verified in Waydroid against an aarch64 image (Adreno through the turnip Vulkan
driver): the library loads, the activity reaches `Resume`, 205 system font files
are parsed, a GPU adapter is selected, and the workspace renders its first
frame. Launch bugs fixed along the way:

- both executors had to share one dispatcher (GPUI asserts the `App` is
  constructed on the main thread);
- the text system's fallback family had to be a real family from `/system/fonts`
  (`.SystemUIFont` resolved to the generic `sans-serif`, which cosmic-text never
  matches by name);
- debug builds read `fs_embed!` assets from the checkout, which does not exist on
  a device — `crates/suzuri_android` enables the `debug-embed` feature so a debug
  APK works;
- the default keymap binds actions from crates that Android does not build (the
  collaboration panel), and `load_default_keymap` used to fail as a whole; it now
  loads with partial failure allowed;
- `rustls-platform-verifier` panics unless it is initialized with the activity,
  so the entry point calls `android::init_with_env` before the editor builds its
  HTTP client.

## Cross-compiling the editor

`crates/zed` cross-compiles as far as the dependency graph allows. The gating in
place so far:

- `crates/zed` only asks for `gpui_platform`'s `screen-capture`, `font-kit`,
  `wayland` and `x11` features on desktop targets.
- `gpui`'s `PlatformScreenCaptureFrame` has a catch-all arm, so enabling
  `screen-capture` on a platform without capture support leaves a unit type
  rather than an undefined one.
- `fs` depends on the `trash` crate only off Android (it has no Android
  backend) and refuses to trash instead of deleting outright; its
  `FileHandle::current_path` uses the `/proc/self/fd` implementation on Android.
- `settings` and `client` have Android arms for the VS Code platform key and the
  reported OS name.

The NDK flags must name the API level themselves here: the toolchain's `clang`
shim is a plain `clang` by name, so cc-rs appends its own
`--target=aarch64-linux-android`, and on that level-less target libc++'s
`<condition_variable>` calls `pthread_cond_clockwait` before the platform
declares it. Naming an explicit level in `CFLAGS`/`CXXFLAGS` fixes it, and any
level from 21 upward compiles. The release workflow takes the other way out: its
`CC`/`CXX` are the NDK's own `aarch64-linux-android26-clang`, a name cc-rs
recognizes as already carrying the target, so the wrapper's level 26 — the
manifest's `minSdkVersion` — stands.

```sh
source ../emthin/emthin-android/.toolchain/env.sh
export CC_aarch64_linux_android="$TOOLCHAIN_BIN/clang"
export CXX_aarch64_linux_android="$TOOLCHAIN_BIN/clang++"
export AR_aarch64_linux_android="$TOOLCHAIN_BIN/llvm-ar"
export CFLAGS_aarch64_linux_android="--target=aarch64-linux-android33 -Wno-unused-command-line-argument"
export CXXFLAGS_aarch64_linux_android="$CFLAGS_aarch64_linux_android"
cargo check -p zed --target aarch64-linux-android
```

With that, `gpui`, `gpui_wgpu`, `gpui_platform`, `gpui_android`, `fs`, `settings`,
`client`, `audio` and `title_bar` build for the target.

The WebRTC stack is gated out entirely. It entered through `crates/audio` (the
echo canceller), which already had a no-op implementation for platforms without
`libwebrtc` — Android joins Windows-GNU and FreeBSD there. The rest came through
`call`/`livekit_client`: `title_bar` keeps its layout but renders no collaborator
list, call controls or screen-share menu, and `crates/zed` does not depend on
`collab_ui` at all on Android (no collaboration panel, channel notes or call
notifications). `cargo tree -p zed --target aarch64-linux-android -i webrtc-sys`
now reports nothing.

The LSP adapters in `crates/languages` each define `GITHUB_ASSET_KIND` and
`ARCH_SERVER_NAME` in a per-platform `impl` block, so each got an Android arm.
None of those projects publish an Android build, so the arm names an artifact
that does not exist rather than pointing at a glibc Linux binary that could
never run on the device.

The paths crate needed Android arms too. There are no XDG or `dirs` lookups on
Android, so `config_dir`, `data_dir`, `state_dir` and `temp_dir` resolve below
`HOME`, which the entry point points at the app's private directory.

The editor runs the desktop startup path unchanged, including the pieces that
only make sense on a desktop. They fail softly and are visible in the log: the
login-shell environment probe cannot spawn a shell, `zlog` cannot install a
second logger, and there is no `crates/grammars/src` to canonicalize.

## The Java component

`crates/zed/android/java` is compiled into the APK's `classes.dex`. It holds two
things the native activity cannot provide on its own.

### Soft keyboard

`app.suzuri.SuzuriActivity` extends `android.app.NativeActivity` and adds an
invisible, focusable `EditText` (`InputProxy`) to the window.
`InputMethodManager` asks the focused view for an `InputConnection` (wrapped
in an `InputConnectionWrapper`), which stages multistage composition and batch
edits locally before forwarding them to the native editor through session-tagged
static native methods:

- `setComposingText`, `setComposingRegion`, `finishComposingText`, `commitText`,
  `setSelection`, and `beginBatchEdit`/`endBatchEdit` drive `InputProxy`'s
  editable buffer and emit `replace_and_mark_text_in_range`,
  `replace_text_in_range`, and `unmark_text` on the focused `InputHandler`, so
  committed text, cursor placement within composing runs, and composing text
  (pinyin candidates, autocorrect previews) all arrive cleanly.
- `deleteSurroundingText` and `deleteSurroundingTextInCodePoints` either edit
  active composing text locally or query a bounded window around the caret and
  delete exact UTF-16 vs. Unicode code-point counts while rounding outward
  across surrogate pairs.
- `sendKeyEvent` and the proxy's `onKeyDown`/`onKeyUp` forward hardware keys to
  GPUI (except when `KEYCODE_DEL` is editing active composing text inside the
  proxy), and `performEditorAction` commits composition and either hides the
  keyboard on `IME_ACTION_DONE` or dispatches Enter.

GPUI's `PlatformWindow::show_soft_keyboard`/`hide_soft_keyboard` go through
`gpui_android::set_soft_keyboard_bridge`, which `crates/suzuri_android` wires to
`SuzuriActivity.showSoftKeyboard`/`hideSoftKeyboard`/`resetComposition` with
session IDs. The IME calls those from the Java thread while window state lives
on the run loop's thread, so text is queued in `gpui_android` and applied
between `poll_events` iterations (and flushed before `MotionAction::Down`).

Three details make the connection work at all:

- `SuzuriActivity` loads `libsuzuri.so` in a static initializer. `NativeActivity`
  loads it from a boot-classpath class, which registers it with the boot class
  loader, while a native method declared on this activity is looked up in the
  libraries of the activity's own loader. Without the preload, every Java to
  native call throws `UnsatisfiedLinkError`.
- `requestFocus` and `showSoftInput` touch the view hierarchy, so they are posted
  to the Java UI thread with `runOnUiThread`; `android_main` runs on its own
  thread and calling them directly throws `CalledFromWrongThreadException`.
- GPUI only requests the keyboard from an explicit editing gesture, which no
  desktop-oriented view here performs, so the window maps
  `TextInputStateChange::FocusGained`/`FocusLost` onto show and hide.

The connection also implements `getTextBeforeCursor`/`getTextAfterCursor`.
`BaseInputConnection` returns null for a view it does not own an `Editable` for,
and LatinIME reads those to decide whether a backspace has anything to delete;
with null it drops the keypress. The text lives on the run loop's thread while
the `InputConnection` getters are synchronous, so the request is parked, the
looper is woken, and the Java thread waits up to 250 ms for the answer. Verified
in Waydroid with the AOSP keyboard: tapping a key commits text into the editor,
backspace deletes it, and the keyboard appears on focus and hides on Escape.
Both lengths are counted in UTF-16 code units, which is the unit
`UTF16Selection` and `InputHandler::text_for_range` already speak, so the count
is subtracted from the caret offset directly and non-Latin text before the
caret needs no conversion. A count that would land inside a surrogate pair is
clipped to the character boundary, shortening the window rather than splitting
a character.

The connection advertises plain `TYPE_CLASS_TEXT | TYPE_TEXT_FLAG_MULTI_LINE`.
`TYPE_TEXT_FLAG_NO_SUGGESTIONS` looks harmless for a code editor but tells the
IME to skip composing text entirely and auto-commit every character, so with it
set there is no inline composition and no autocorrect: a word typed on the AOSP
keyboard arrives one `commitText` at a time instead of one underlined
`setComposingText` that the space bar replaces.

### Hardware keys

Android key events reach GPUI as keystrokes, which only trigger keybindings:
GPUI gets typed characters from the platform's text input, not from keys. Real
hardware typing therefore needs two pieces:

- the character the key types, which the NDK does not provide. `KeyEvent`
  carries a key code and a meta state only, so `SuzuriActivity.unicodeChar`
  resolves them through `KeyCharacterMap`, cached per input device, and
  `crates/suzuri_android` installs a `gpui_android::KeyCharacterMap` over JNI;
- insertion. `gpui_android` fills `Keystroke::key_char` and, when nothing
  consumed the key, inserts it into the focused input handler, which is what
  the Wayland and X11 backends do as well. Keys GPUI has no name for
  (punctuation such as `-`, `,`, `[`) skip the keystroke and insert directly.

Without the `KeyCharacterMap` bridge only letters, digits, and the space bar
would type, and only on a US layout.

### Fonts

`/system/fonts` is loaded wholesale, but files above `MAX_FONT_FILE_SIZE` are
skipped, and the CJK collections are the reason that limit has to clear 24 MB:
`NotoSansCJK-Regular.ttc` is about 19 MB and `NotoSerifCJK-Regular.ttc` about
24 MB, so an 8 MB cap turned every Chinese, Japanese, and Korean character in
the editor into a missing glyph box even though the IME's own candidate bar
rendered them fine.

On Android 13+, `/system/fonts/NotoColorEmoji.ttf` uses `COLR` v1 outlines,
which `swash` cannot rasterize. The font loader checks `font_has_cbdt_tables`
and skips a system `NotoColorEmoji.ttf` that lacks `CBDT` tables, falling back
to `assets/fonts/NotoColorEmoji.ttf` via the NDK `AAssetManager`. Pass
`--emoji-font` (or `SUZURI_ANDROID_EMOJI_FONT`) to `script/package-apk` to
bundle a CBDT `NotoColorEmoji.ttf` uncompressed (`-0 ttf`); the release workflow
downloads Google's Noto Color Emoji v2.047 release and verifies its SHA-256.

### Clipboard

`ClipboardManager` has no NDK API, so `SuzuriActivity.getClipboardText`/
`setClipboardText` own the calls and `crates/suzuri_android` installs a
`gpui_android::ClipboardBridge` that reaches them over JNI. Reads coerce the
first clip item to text and return null when the clip is empty or of another
type; writes replace the clip with plain text. `Platform::read_from_clipboard`
and `write_to_clipboard` are wired to that bridge, so `Ctrl+C`/`Ctrl+V` in the
editor and the command palette use the system clipboard.

### Opening URLs

`startActivity` is Java-only as well. `SuzuriActivity.openUrl` wraps the string
in an `ACTION_VIEW` intent and `crates/suzuri_android` installs a
`gpui_android::UrlOpener` that reaches it over JNI, so `Platform::open_url`
launches the system's handler: in Waydroid, running `zed: open docs` from the
command palette brings up the browser (`org.lineageos.jelly`), which becomes the
resumed activity while Suzuri keeps running behind it. A device with no
application for the scheme logs the miss from `openUrl` instead of letting
`ActivityNotFoundException` kill the process. A host that installs no opener —
an embedder without this activity — falls back to the platform's `open_urls`
callback.

### File and save dialogs

The editor reads and writes plain paths, and the system's picker hands back
`content://` URIs, which no filesystem call can open. `SuzuriActivity` therefore
copies what the user picks into `cache/documents` with `ACTION_OPEN_DOCUMENT`,
creates an empty copy there for `ACTION_CREATE_DOCUMENT`, and returns each local
path together with the URI of the document it stands for.
`crates/suzuri_android` installs a `gpui_android::PathPromptBridge` that starts
both pickers and keeps the pairs, and a thread it starts compares the copies'
modification times twice a second and copies a changed copy back through
`ContentResolver`, so saving in the editor reaches the document the user chose.
Timestamps rather than an inotify or `FileObserver` watch: a save writes a
temporary file and renames it over the target, which loses a watch on the
inode, and the only `FileObserver` callback the current platform jar offers
arrived in API 29.

The copies live in the cache, so Android may delete a document the editor still
has open while it is in the background; read it back from the picked location
before relying on it after a long spell away from the app.

Choosing a folder is not supported, because a tree picker would have to mirror
an arbitrary directory tree into the cache. `prompt_for_paths` with
`directories` set reports that, and the workspace falls back to its in-app path
prompt just as it does when a desktop portal is missing.

### TLS verification

`rustls-platform-verifier` loads `org.rustls.platformverifier.CertificateVerifier`
by name and calls it statically; without that class every HTTPS request fails
with `failed to call native verifier`. The class in this tree is a Java port of
the Kotlin component from the crate's AAR, reduced to the release path (the
mock-root test switches are dropped). The class name, method signature and the
`code`/`message` fields of `VerificationResult` are its ABI with the Rust side
and must not be renamed.

One deliberate difference from upstream: Android reports a certificate whose
issuer publishes no OCSP responder as a revocation failure rather than an
undetermined status, and `SOFT_FAIL` does not cover it. Let's Encrypt's current
intermediates are such issuers, so taking that at face value rejects most of the
web (`invalid peer certificate: Revoked`). The port treats that specific
exception as "no revocation data available" and accepts the chain, the same way
upstream already handles chains under a non-public root. See
[rustls-platform-verifier#221](https://github.com/rustls/rustls-platform-verifier/issues/221).

With that, `api.zed.dev` and the extension host are reachable in Waydroid and
the first extension installs over HTTPS.

## Remaining work

1. Reduce the binary further. The release workflow links with `--icf=all` and
   sets `panic = "abort"` (see the workflow for why both are safe on Android).
   Together they take `.text` from 196 MB to 152 MB: a 202 MB `libsuzuri.so`
   after `llvm-strip --strip-all`, and an 84 MB APK that installs in about two
   seconds and reaches its first frame in under a second in Waydroid. Most of
   that is `abort`: on its own it was worth 19% of the APK, and ICF 3% with
   unwinding still in place. ICF gains more once panics abort (10 MB of `.text`
   rather than 7.5 MB), because removing landing pads leaves more function
   bodies identical. The debug build is 1.4 GB unstripped, 474 MB stripped, and
   a 129 MB APK.

   The language grammars are not the bulk. `llvm-nm --size-sort --demangle` over
   the unstripped library attributes 11 MB of a 195 MB `.text` to the grammar
   parse tables, scanners, and lex tables; the rest is monomorphized generic
   code (`core` and `gpui` are about 30 MB each) and the unwind machinery, of
   which 13 MB of `.eh_frame` and 12 KB of `.gcc_except_table` survive the move
   to `abort` (down from 21 MB and 12 MB). Splitting the grammars into a
   separately loaded library therefore buys RAM and startup time, not APK size
   — every file still ships inside the APK — and costs a `dlopen` indirection
   in the language registry.
2. Composition has only been exercised through a test IME. Inline composing text
   works: `com.emthin.pad.TestComposingIme` can be driven from the host with
   `adb shell content call --uri content://com.emthin.pad.ime --method compose
   --arg <text>` (and `finish`/`commit`), and it replaces the pending run in
   place as the string grows, renders CJK through the bundled fonts, and commits
   an emoji as one character. With the CBDT `NotoColorEmoji.ttf` asset bundled
   (`--emoji-font`), emoji render in color on Android 13+ as well. What is still
   untested is a real pinyin IME on the touch path: taps injected with
   `adb shell input tap` never reached Shiyu's keyboard in Waydroid, so its
   candidate bar could not be driven. Text Shiyu commits does land (`年` arrives
   and backspace removes it), so only the composition preview is unobserved
   with a real IME.

### Not implemented in the backend yet

- Credential storage, thermal status, and keeping the screen awake. Each logs
  rather than silently pretending to work.

## Licensing

`crates/gpui_android` is mostly original code under this repository's
Apache-2.0/GPL-3.0 terms. `crates/gpui_android/src/frame_pacer.rs`,
`crates/gpui_android/src/android/frame_source.rs`,
`crates/gpui_android/src/android_helpers.rs`, and the `InputProxy` IME bridge in
`crates/zed/android/java/app/suzuri/SuzuriActivity.java` include code adapted
from [gpui-mobile](https://github.com/itsbalamurali/gpui-mobile) (Copyright
Balamurali Pandranki) under its Apache-2.0 license option, with attribution and
modification notices preserved in those files.

If `--emoji-font` bundles Google's `NotoColorEmoji.ttf`, that font is licensed
under `OFL-1.1`.

`crates/zed/android/java/org/rustls/platformverifier` is derived from
`rustls-platform-verifier`'s Android component, which is dual licensed
`MIT OR Apache-2.0`; the source files carry a header recording that. The Java
port is only consumed through that crate's documented JNI contract.
