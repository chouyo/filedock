# FileDock

Windows desktop application for managing file categories and their monitored directories, with cross-application drag-and-drop support.

## Repository Layout

- `app/` — current FileDock desktop application (React + Tauri)
- `web/` — reserved for the future FileDock product website
- `docs/` — shared project documentation
- `.github/` — repository automation and workflows

## Tech Stack

| Layer | Choice |
|---|---|
| Desktop framework | Tauri 2.0 |
| Frontend | React 18 + TypeScript + Vite |
| Styling | Tailwind CSS |
| Drag (cross-app) | `tauri-plugin-drag` (`@crabnebula/tauri-plugin-drag`) |
| Drag sort | `@dnd-kit/core` + `@dnd-kit/sortable` |
| File/dir dialog | `@tauri-apps/plugin-dialog` |
| Clipboard | `@tauri-apps/plugin-clipboard-manager` |
| Updater | `tauri-plugin-updater` |
| Single instance | `tauri-plugin-single-instance` |
| System tray | Tauri built-in (`tray-icon` feature) |
| Local storage | `dirs` + `serde_json` (atomic writes) |
| File scanning | `walkdir` + `glob` + `regex` |
| Concurrency | `tokio::sync::Mutex` (per-category serialization) |
| i18n | Custom (React Context + JSON) |

## Commands

| Command | Description |
|---|---|
| `. .\setup-env.ps1` / `source ./setup-env.sh` | Set up a repo-local Node + Rust + Tauri CLI toolchain in `sdk/` (needs `fnm` in `tools/`; `rustup-init` is downloaded if missing) |
| `cd app && npm install` | Install frontend dependencies |
| `cd app && npm run dev` | Start Vite dev server |
| `cd app && npm run tauri dev` | Start Tauri dev (Rust + Vite) |
| `./app/scripts/dev.ps1` | Start Tauri dev (Rust + Vite) from the repository root |
| `cd app && npm run build` | Build frontend for production |
| `cd app && npm run tauri build` | Build production app (default config) |
| `cd app && npm run typecheck` | TypeScript type checking |
| `cd app && npm run lint` | ESLint |
| `cargo check` (in `app/src-tauri/`) | Check Rust compilation |
| `./examples/scripts/run-all.sh [size]` (in `app/src-tauri/`) | Run the file search benchmarks (seekr / walk + notify + SQLite / Spotlight vs. the current scanner) and print a comparison; `run-all.ps1` on Windows. See `app/src-tauri/examples/README.md` |
| `cargo run --release --example bench_<name> -- --help` (in `app/src-tauri/`) | Run one benchmark program (`bench_dataset`, `bench_current`, `bench_seekr`, `bench_native`, `bench_spotlight`, `bench_compare`) |

## Build Variants

Five WebView2 install modes are supported. All use NSIS `currentUser` install mode.

| Type | Config | Size | Offline | Description |
|---|---|---|---|---|
| skip | `app/src-tauri/tauri.conf.skip.json` | ~3MB | — | Assumes WebView2 already installed; no installation step |
| download | `app/src-tauri/tauri.conf.download.json` | ~3MB | No | Downloads bootstrapper at install time (network required) |
| embed | `app/src-tauri/tauri.conf.embed.json` | ~4MB | No | Embeds bootstrapper; downloads runtime at install time |
| offline | `app/src-tauri/tauri.conf.offline.json` | ~180MB | Yes | Embeds full WebView2 offline installer |
| fixed | `app/src-tauri/tauri.conf.fixed.json` | ~180MB | Yes | Bundles a fixed/pinned WebView2 runtime |

All variants are built by `app/scripts/build-windows.ps1`, which also renames the installer with the type suffix.
`app/scripts/build-<type>.ps1` are thin wrappers around it. CI (`.github/workflows/build.yml`) uses the same script.

Build any variant (from the repository root):
```powershell
./app/scripts/build-windows.ps1 -Type <type>
# or the per-type wrapper:
./app/scripts/build-<type>.ps1
```

Build all variants at once:
```powershell
./app/scripts/build-all.ps1
```

Installers are written to `app/src-tauri/target/release/bundle/nsis/` as
`FileDock_<version>_x64-setup-<type>.exe` (e.g. `FileDock_1.0.0_x64-setup-skip.exe`).

### fixed prerequisites
1. Download the Fixed Version x64 WebView2 runtime `.cab` from Microsoft. Evergreen installers and x86 runtimes cannot be used for the x64 build.
2. Put one x64 CAB or extracted x64 runtime in `app/src-tauri/webview2-runtime/`, or pass the CAB or extracted folder with `-RuntimePath` to `app/scripts/build-fixed.ps1` or `app/scripts/build-all.ps1`. The script temporarily extracts CABs.

## Config File Locations

- `%APPDATA%\FileDock\config.json` — categories + session
- `%APPDATA%\FileDock\settings.json` — language, closeAction, columns, windowState

## Icon Generation

```powershell
./app/scripts/generate-icons.ps1                            # expects app/app-icon.png by default
./app/scripts/generate-icons.ps1 -Source src-tauri/icons/icon.png  # custom source, relative to app/
```

Or use Tauri's icon generator directly from `app/`:
```bash
cd app
npx tauri icon path/to/source.png
```

## Key Architecture Notes

- **Drag plugin**: Requires `drag:default` permission in `app/src-tauri/capabilities/default.json`. Without it, drag silently fails.
- **Dark mode**: Applied by default via `document.documentElement.classList.add('dark')`.
- **Config persistence**: All changes written immediately via atomic write (temp file + rename).
- **File scanning**: Per-category serialization via `tokio::sync::Mutex`; prevents concurrent scans of the same category.
- **Window state**: Saved on Move/Resize with 500ms debounce; restored on startup with 4-level monitor matching.
- **Maximize (macOS)**: Always go through `app/src-tauri/src/maximize.rs` (`toggle` / `set_maximized`), never `window.maximize()` directly. The window is borderless, and tao's animated maximize leaves WKWebView visibly lagging behind the window. On macOS the module sizes the webview to the final frame first, waits for it to render, then runs the animation. Other platforms use `maximize()`/`unmaximize()`.
- **Keyboard shortcuts**: Browser default shortcuts are disabled. Release builds turn off WebView2 browser accelerator keys natively (`app/src-tauri/src/webview.rs`); `app/src/lib/shortcuts.ts` blocks every Ctrl/Cmd/Alt/F-key combination not in its `WHITELIST`. Add new shortcuts to the whitelist. Dev builds keep F5 and F12.
- **Display name**: The user-facing name is "File Dock", but `productName` stays `FileDock` because it drives the installer, executable and `.app` file names. The display name is set separately in the window title, `app.name` locale key, tray tooltip, macOS menu (`app/src-tauri/src/menu.rs`) and macOS `Info.macos.plist` + `macos/*.lproj/InfoPlist.strings`. Finder only uses the localized name when `CFBundleDisplayName` in `Info.macos.plist` equals the bundle file name (`FileDock`).
- **Single instance**: Second launch focuses existing window instead of creating a new one.
