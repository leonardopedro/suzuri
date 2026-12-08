# Third-Party License & Attribution Notice: `emthin` Wayland Compositor

Suzuri's embedded Wayland compositor and IDE tab viewer (`crates/wayland_view`)
is derived from components in **`emthin`** (`../emthin/emthin-android/src/wayland.rs`)
and **`termux-app`** (`../termux-app`, `TermuxShellEnvironment.java` and
`emthin-wl-demo.c`).

## Upstream Licenses & Attribution

1. **`emthin`** (`../emthin/emthin-android/src/wayland.rs`)
   - **License**: GNU General Public License v3.0 (`GPL-3.0`, see `../emthin/LICENSE`).
   - **Referenced components**: Pure-Rust `AF_UNIX` `SOCK_STREAM` + `SCM_RIGHTS`
     Wayland wire protocol codec and surface/toplevel/SHM/input state machine
     (`wl_compositor`, `wl_shm`, `xdg_wm_base`, `wl_seat`, `wl_output`).

2. **`termux-app`** (`../termux-app`)
   - **License**: GNU General Public License v3.0 only (`GPL-3.0-only`, see `../termux-app/LICENSE.md`).
   - **Referenced components**: Android Wayland runtime environment conventions
     (`XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY`, `GDK_BACKEND`, `QT_QPA_PLATFORM`,
     `SDL_VIDEODRIVER`, `MOZ_ENABLE_WAYLAND`).

## License Compatibility

- `crates/wayland_view` is licensed under `GPL-3.0` and linked only into
  GPL-3.0-or-later Suzuri application crates (`crates/zed` and
  `crates/suzuri_android`, see [`LICENSE-GPL`](../../../LICENSE-GPL)).
- Apache-2.0-licensed library crates (`gpui`, `gpui_android`, `util`) contain
  no GPL-3.0 code.
