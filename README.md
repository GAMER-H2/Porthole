<img src="assets/icon.svg" width="96" alt="Porthole icon">

# Porthole

The Wayland compositor of [Hotdesk](https://github.com/GAMER-H2/hotdesk). It shows a
desktop that lives on a server, next to ordinary Linux apps and games that run on this PC.

> [!WARNING]
> **This project is completely AI coded.** Every line, including the tests and this
> README, was written by an AI (Claude). It has run in
> virtual machines and on **one real PC**. Look through the code
> before you trust it.

## Install

Porthole comes with Hotdesk, and does little without it. To build only Porthole, with Rust,
libinput, libseat, GBM, udev, xkbcommon and pixman installed:

```
cargo install --locked --git https://github.com/GAMER-H2/porthole porthole
```

## Use

| Command | What it does |
| --- | --- |
| `porthole` | Use the screen of this PC, or a window if a desktop is already running |
| `porthole --drm` | Use the screen and input devices of this PC |
| `porthole --nested` | Open a window on a running desktop (untested) |
| `porthole --headless 1280x720` | Draw without a screen, for tests. `1280x720@144` sets the rate. With `--gpu /dev/dri/renderD128`, apps can use that graphics card |
| `porthole --scale 1.5` | Size of everything. Otherwise it follows from the size of the screen |

| Key | What it does |
| --- | --- |
| Super | Launcher |
| Super + ← → | Next space |
| Alt + Tab | Next window |
| Alt + F4 | Close the window |
| Super + F | Full screen, and back |
| Volume keys | Passed on to Hotdesk |
| Ctrl + Alt + F1 to F12 | Another console |

## Good to know

- Moving, resizing and scrolling happen on this PC and never wait for the server.
- A window that covers the screen is handed to the display hardware without a copy, if the
  hardware can. If the screen supports it, it then also waits for each of the game's frames (VRR, off with
  `PORTHOLE_VRR=0`). Neither has been checked on a real screen.
- A game's frame is shown once the graphics card has finished it, so a slow game doesn't slow down the rest.
- X11 apps work through [xwayland-satellite](https://github.com/Supreeeme/xwayland-satellite).
- It uses one screen at a time. When that is unplugged, it goes on with another.
- The keyboard layout comes from the `XKB_DEFAULT_*` variables.
- Not there yet: a desktop across several screens, touch, and screen sharing.
- `ui-host` programs talk to it over a private socket with shared memory. The messages are in
  [crates/ipc](crates/ipc/src/lib.rs).

## Licence

Copyright (C) 2026 GAMER-H2. Porthole is free software under the
[GNU General Public License, version 3](LICENSE).
