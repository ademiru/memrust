# MemRust

memrust shows how much memory Windows is using and frees it on request, on a schedule, or when usage gets high. Windows 10 and 11.

![memrust](docs/screenshot.png)

## Downloads

[memrust-setup.exe](https://github.com/ademiru/memrust/releases/latest/download/memrust-setup.exe) installs memrust for your user in `%LOCALAPPDATA%\Programs\memrust`, adds a Start menu shortcut and registers an uninstaller under **Settings → Apps**. Uninstalling removes the program, the sign-in task, the shortcuts, the settings and the cleanup history. The installer does not need administrator rights. memrust asks for them once when it starts, because emptying memory lists needs them. If you choose **Start at sign-in**, it starts with those rights at every sign-in without asking again.

For a portable copy, use [memrust.exe](https://github.com/ademiru/memrust/releases/latest/download/memrust.exe) instead. It is the same program without the install step.

Each release lists the SHA-256 hash of `memrust.exe`, and the same hash is attached as `memrust.exe.sha256`. To check a download in PowerShell:

```
(Get-FileHash memrust.exe).Hash
```

Releases are also signed (`memrust.exe.sig`, ECDSA P-256). The public key is built into memrust, and it installs an update only if the signature matches. If someone replaced the files on a release page, the update would be refused.

It updates itself from this repository's releases. To update by hand, run `memrust.exe --update`.

## What it does

memrust sits in the tray and shows memory load as a number. Click the number to open the window. Right-click it for the menu.

It cleans eight regions:

- working sets
- system file cache
- disk write cache
- modified page list
- standby list
- low-priority standby list
- registry cache
- identical pages (combined)

**Standard** cleans everything except the modified and standby lists, which can make apps stutter for a moment. **Deep** cleans all eight.

Each cleanup is logged with the memory it released and how long it took. One minute later memrust measures usage again and adds it to the entry, so you can see how long the drop lasts. On a 64 GB machine, a standard cleanup released 3.3 GB in 5.2 s.

Auto clean runs at a usage threshold (90% by default) or on a fixed interval. Two threshold cleanups are always at least two minutes apart. If a cleanup frees under 2% of memory, the threshold rule waits ten minutes before trying again. Before a game or a stream, pause it for 30 minutes from the tray menu or Settings; it resumes on its own, and manual cleanups still work.

Apps can be excluded from working set cleanup. Type the exe name, or pick it from the running apps, sorted by memory use.

Other features:

- hotkey, `Ctrl+Shift+F1` by default
- middle-click the tray icon to clean
- starts at sign-in through a scheduled task, so there is no UAC prompt each time
- English and Turkish
- portable mode: put an empty `config.toml` next to the exe

## Resource use

The tray process is a single Win32 message loop. Once a second it reads two kernel counters and redraws the icon if the number changed. The window runs as a separate process. When you close it, its memory goes back to the system.

Measured with the release build:

| | |
|---|---|
| Tray process, private memory | 2.2 MB |
| Window, private memory | 4.8 MB |
| Window open, warm | 22–32 ms |

## Command line

```
memrust.exe                 tray icon and window
memrust.exe --tray          tray icon only
memrust.exe --clean         clean the standard regions, then exit
memrust.exe --clean=full    clean all regions
memrust.exe --clean=0x3F    clean by region mask (Mem Reduct's bit values)
memrust.exe --update        install the latest release
memrust.exe --install       install for this user (what memrust-setup.exe does)
memrust.exe --uninstall     remove memrust, its settings and history
```

Exit codes: 0 done, 2 not elevated, 3 another cleanup running, 4 no regions selected, 64 bad argument.

## Built with

- Rust, MSVC target, statically linked C runtime
- [Slint](https://slint.dev) for the window, with the software renderer so no GPU driver is loaded
- Win32 through [windows-sys](https://crates.io/crates/windows-sys) for the tray icon, menu, hotkey and scheduled task
- NT API (`NtSetSystemInformation`) for the cleanup itself
- WinHTTP and CNG SHA-256 for updates
- GitHub Actions: every push to `main` is tested, built and published as a release

Code: about 78% Rust and 22% Slint.

## Building

You need Rust 1.95 or newer and the MSVC build tools.

```
cargo build --release
cargo test
```

## License

GPL-3.0. The cleanup regions follow [Mem Reduct](https://github.com/henrypp/memreduct) by Henry++, so a mask from its config works here too.
