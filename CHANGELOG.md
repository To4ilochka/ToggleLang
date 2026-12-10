# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-10

### Added
- Automatically switch the active Windows 11 input language to a newly re-enabled layout or IME immediately — both in the GUI flyout (without closing it) and via CLI (`enable` / `toggle`).
- Instant CLI-to-tray synchronization (`WAKE_WPARAM_CLI_SYNC`) so running CLI commands (`enable`, `disable`, `toggle`, `activate`, `restore`, `enforce`) immediately sync the resident tray icon and open flyout.
- RAII `TsfThreadFocusGuard` (`ITfThreadMgr`, primary/transient `ITfDocumentMgr`, `AssociateFocus`, and `pulse_focus()`) so Windows 11's `ctfmon.exe` / `InputSwitch.dll` tracks live profile switches on the open flyout thread.

### Changed
- Replaced the standalone `WS_EX_TOOLWINDOW` flyout window with a Win32 owned popup (`ToggleLangOwnerWnd` hidden tool-owner + `ToggleLangFlyoutWnd` without `WS_EX_TOOLWINDOW`), keeping the flyout off the Taskbar and `Alt+Tab` while enabling live Windows 11 taskbar language indicator updates.
- Hardened TSF and Win32 layout switching: flush the `msctf.dll` assembly list cache (`TF_InvalidAssemblyListCacheIfExist`), pre-activate HKLs with `KLF_SETFORPROCESS`, enforce the null-`HKL` COM contract for IMEs in `ITfInputProcessorProfileMgr::ActivateProfile`, resolve focused child / XAML Island / UWP `CoreWindow` targets via `GetGUIThreadInfo`, and cleanly restore or flush target focus on flyout dismissal (`DismissMode`).
- Upgraded Windows bindings from `windows 0.62.2` / `windows-numerics 0.3.1` to `windows 0.101.0` / `windows-numerics 0.101.0`, adapting `BSTR` UTF-16 conversion and `Vector2`/`Matrix3x2` constructors.
- Grouped `windows` and `windows-*` Cargo dependency updates in `.github/dependabot.yml` so synchronized `windows-rs` releases are opened as a single PR.

### Fixed
- Fixed `WM_ACTIVATE` handling and focus loss across hide/reopen cycles (`DefWindowProcW` delegation and explicit `SetFocus` + `ITfThreadMgr::SetFocus`).
- Fixed transactional rollback in `ApplyPlan` to restore the previous active input profile (as well as the enabled layout list) when applying or persisting fails.
- Fixed a race where `RegistryWatcher` on the resident tray process could prune layouts disabled externally via CLI (`LayoutManager::sync_with_system` now reloads persisted state before reconciliation).

## [0.1.1] - 2026-11-24

### Changed
- Upgraded Windows bindings from `windows 0.58` to `windows 0.62.2` and `windows-numerics 0.3` with stricter `Option`-typed Win32 handles and Direct2D numeric types.
- Updated GitHub Actions workflows to `actions/checkout@v7`.
- Documented `windows 0.62` `raw-dylib` toolchain requirements for `x86_64-pc-windows-gnu` in `CONTRIBUTING.md`.

## [0.1.0] - 2026-11-24

### Added
- Native Windows 11 system tray utility with Fluent 2 Acrylic flyout (Direct2D + DirectWrite, Dark/Light mode, accent color sync, Per-Monitor V2 DPI, VSync animations, keyboard navigation).
- Per-layout temporary hide/restore via `input.dll` & TSF COM APIs for both keyboard layouts and IMEs, preserving exact original layout order.
- Safety invariants: prevents disabling the last active layout, switches away cleanly when hiding the active layout, and rolls back automatically on errors.
- Two tray icon modes: minimalist Fluent vector icon and dynamic language keycap (`EN`, `RU`, `UK`, etc.).
- Live Windows language registry watcher to keep external Windows Settings changes in sync.
- Per-user autostart toggle (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) and single-instance wake guard.
- Atomic state persistence (`%LOCALAPPDATA%\ToggleLang\state.json`) and auto-generated emergency recovery script (`restore-all.ps1`).
- Full CLI (`list`, `disable`, `enable`, `toggle`, `activate`, `restore`, `enforce`, `inspect`, `watch`).

[Unreleased]: https://github.com/To4ilochka/ToggleLang/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/To4ilochka/ToggleLang/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/To4ilochka/ToggleLang/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/To4ilochka/ToggleLang/releases/tag/v0.1.0
