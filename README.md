# OneClick

Launch multiple applications with a single click. Organize your apps into named groups, then launch them all at once — no scripting, no fuss.

## Features

- **Group apps** — create named groups and add any `.exe` to them
- **One-click launch** — fire all apps in a group simultaneously
- **Desktop shortcuts** — create a `.lnk` on your desktop for any group
- **Drag-and-drop reorder** — arrange groups in any order
- **Start Menu picker** — browse installed apps directly from the Start Menu
- **Portable** — just run the `.exe`, no installation required
- **Privacy-first** — all data stored locally in a single JSON file. No telemetry, no accounts, no internet access
- **Lightweight** — built with Tauri, ~8 MB footprint

## Download

Get the latest release from the [Releases](https://github.com/rey-martin/OneClick/releases) page.

| Package | Description |
|---|---|
| `OneClick.exe` | Standalone portable executable |
| `OneClick_x64-setup.exe` | NSIS installer (adds Start Menu entry) |
| `OneClick_x64_en-US.msi` | Windows Installer package |

**Requires:** [WebView2 Runtime](https://developer.microsoft.com/en-us/microsoft-edge/webview2/) (included on Windows 10+)

## Quick Start

1. Run the executable
2. Type a group name in the sidebar and click **+ Add**
3. Add apps to the group — use **Browse** to pick an `.exe` or **Apps ▾** to search the Start Menu
4. Select the group and click **▶ Launch group** to launch every app in it
5. Click **⋮** next to any group to rename or delete it
6. Drag groups up and down to reorder them
7. Click **Create shortcut** to place a desktop shortcut for any group

## Screenshots

![OneClick screenshot](screenshots/oneclick.png)

## Building from Source

### Prerequisites

- [Rust](https://rustup.rs/)
- [Node.js](https://nodejs.org/) (v18+)
- [WebView2 Runtime](https://developer.microsoft.com/en-us/microsoft-edge/webview2/) (Windows 10+ includes it)

### Build

```powershell
git clone https://github.com/rey-martin/OneClick.git
cd OneClick
npm install
npm run tauri build
```

The compiled executable will be at `src-tauri/target/release/OneClick.exe`.

## Tech Stack

- **Desktop shell:** [Tauri 2](https://v2.tauri.app/)
- **Frontend:** [Vue 3](https://vuejs.org/) + [TypeScript](https://www.typescriptlang.org/)
- **Backend:** [Rust](https://www.rust-lang.org/)

## License

[MIT](LICENSE)
