# cosmic-app-cycle

An <kbd>Alt</kbd>+<kbd>`</kbd> window switcher for the [COSMIC](https://github.com/pop-os/cosmic-epoch) desktop. It cycles between windows of the **currently focused app**, the way macOS and GNOME do. COSMIC's built-in <kbd>Alt</kbd>+<kbd>Tab</kbd> switcher shows every window of every app.

While you hold <kbd>Alt</kbd>, a popup in the middle of the screen lists the app's windows by title. When you let go of <kbd>Alt</kbd>, focus moves to the highlighted window.

## Usage

| Keys | Action |
|---|---|
| <kbd>Alt</kbd>+<kbd>`</kbd> | Open the switcher and select the next window of the focused app |
| <kbd>`</kbd>, <kbd>Tab</kbd>, <kbd>→</kbd>, <kbd>↓</kbd> (Alt held) | Next window |
| <kbd>Shift</kbd>+<kbd>`</kbd>, <kbd>Shift</kbd>+<kbd>Tab</kbd>, <kbd>←</kbd>, <kbd>↑</kbd> (Alt held) | Previous window |
| Release <kbd>Alt</kbd> / <kbd>Enter</kbd> | Switch to the selected window |
| <kbd>Esc</kbd> | Close the popup without switching |

A quick tap of <kbd>Alt</kbd>+<kbd>`</kbd> switches straight to the next window. If the app has only one window, nothing happens.

```
cosmic-app-cycle          # step forward
cosmic-app-cycle --prev   # step backward
cosmic-app-cycle --list   # print all windows (* = focused) and exit
DBG=1 cosmic-app-cycle    # log key, modifier and socket events to stderr
```

## Install

```sh
cargo build --release
install -Dm755 target/release/cosmic-app-cycle ~/.local/bin/cosmic-app-cycle
```

The build needs the xkbcommon development package (`sudo apt install libxkbcommon-dev`). If you can't install it, a pkg-config shim works too. `.cargo/config.toml` already adds `.build/lib/pkgconfig` to the search path:

```sh
mkdir -p .build/lib/pkgconfig
ln -sf /lib/x86_64-linux-gnu/libxkbcommon.so.0 .build/lib/libxkbcommon.so
cat > .build/lib/pkgconfig/xkbcommon.pc <<'EOF'
prefix=${pcfiledir}/../..
libdir=${prefix}/lib
Name: xkbcommon
Description: shim for runtime-only libxkbcommon
Version: 1.6.0
Libs: -L${libdir} -lxkbcommon
Cflags:
EOF
```

### Bind the shortcut

Add these lines to `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/custom` (create the file if needed, keeping the outer `{ }`):

```ron
{
    (modifiers: [Alt], key: "grave"): Spawn("/home/YOU/.local/bin/cosmic-app-cycle"),
    (modifiers: [Alt, Shift], key: "grave"): Spawn("/home/YOU/.local/bin/cosmic-app-cycle --prev"),
}
```

COSMIC picks up the change right away. You can also add the shortcuts under Settings → Keyboard → Keyboard Shortcuts → Custom Shortcuts.

## How it works

- **Finding windows:** [`ext_foreign_toplevel_list_v1`](https://wayland.app/protocols/ext-foreign-toplevel-list-v1) lists the open windows with their app IDs and titles. `zcosmic_toplevel_info_v1` reports which window is focused or minimized. cosmic-comp sends that state on its next refresh rather than right away, so the program waits up to about 100 ms for it.
- **Switching:** `zcosmic_toplevel_manager_v1` activates the chosen window, un-minimizing it first if needed.
- **The popup:** a `wlr-layer-shell` overlay surface with exclusive keyboard focus, so it can see when Alt is released. It is drawn in software into an shm buffer, with text from [fontdue](https://github.com/mooman219/fontdue) using the system `sans` font (via `fc-match`).
- **Repeat presses:** COSMIC handles global shortcuts itself, so each further <kbd>`</kbd> press starts a new process. The first process listens on an abstract unix socket (`cosmic-app-cycle-$UID`). Later processes send it `next` or `prev` and exit. If the same press also reaches the popup as a key event, a 120 ms guard ignores the duplicate.

## Limitations

- **Order:** windows cycle in the order they were opened, not most-recently-used order.
- **Workspaces:** windows on every workspace are included, and activating one switches to its workspace.
- **Popup style:** no thumbnails or app icons, and the colors are fixed rather than taken from the COSMIC theme.
- **Scaling:** only whole-number display scaling is handled. Fractional scaling works but the popup may look soft.
