# ![][logo] oksyd

[![Install on Ubuntu 26.04 amd64][ubuntu]](#install)
[![License: Apache-2.0][license]](LICENSE)

A keyboard-first launcher for Ubuntu Desktop.

Press `Alt+Space`, type a query, then press `Enter`.

| Try | Action |
| --- | --- |
| `firefox` | Open Firefox |
| `/invoice` | Find files in indexed folders |
| `= 2 km to m` | Convert units and copy the result |
| `> uname -r` | Run a shell command |
| `;meeting` | Search [clipboard history](#clipboard-privacy) |
| `github` | Copy a one-time code for a saved GitHub account |
| `screenshot` | Capture, annotate, and copy without saving a file |

In the main window, press `Ctrl+/` to see shortcuts for the current page.

## Install

Download the `.deb` and `SHA256SUMS` from the same [release] into an empty folder.
Run this command in that folder to verify and install the package.

```sh
sha256sum --check --strict SHA256SUMS && sudo apt install ./oksyd_*_amd64.deb
```

Open **oksyd** from the app menu. On Wayland, approve the shortcut prompt.

Passkeys require the [Firefox extension].

## Clipboard privacy

Clipboard history is off by default. Enable it in **Settings → Clipboard**, then press `Super+Shift+V` to browse.
History stays in memory unless you enable encrypted local storage.

Before sharing your screen, turn on **Privacy mode** from the tray to pause recording and hide previews and clipboard search results.
The local filter skips recognized credentials, including GitHub tokens, but it can miss secrets.

[logo]: ./resources/assets/hicolor/32x32/apps/io.oksyd.Oksyd.png
[ubuntu]: https://img.shields.io/badge/Install-Ubuntu%2026.04%20amd64-E95420?logo=ubuntu&logoColor=white
[license]: https://img.shields.io/badge/License-Apache--2.0-3B72A6
[release]: https://github.com/oksyd/oksyd/releases
[Firefox extension]: https://github.com/oksyd/oksyd/tree/main/extensions/firefox
