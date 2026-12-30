# SteamController-Dongle-Flash

[English](README.md) | [简体中文](README.zh-CN.md)

Restore **SteamController 2015 dongles** flashed with **SteamVR Watchman firmware** back to Steam Controller firmware. A standalone Windows x64 Rust CLI: no Python, external `hidapi.dll`, or Valve updater is required for restoration.

**This is destructive firmware work. Entering bootloader may already erase page 0. Backups made afterwards cannot recover the original page 0. Hardware damage or an unrecoverable dongle is possible.**

## Download

Get `SteamController-Dongle-Flash.exe` from [Releases](https://github.com/Sonic853/SteamController-Dongle-Flash/releases/latest). Compare its SHA-256 with the release's `SHA256SUMS.txt`:

```powershell
Get-FileHash .\SteamController-Dongle-Flash.exe -Algorithm SHA256
```

The executable is unsigned. Firmware is **not included, downloaded, or embedded**. Obtain the supported `d0ggle.bin` from your own Steam installation, commonly:

```text
C:\Program Files\Steam\controller_base\d0ggle.bin
```

Your Steam directory may differ. Only this exact image is accepted; there is no hash override:

| Property | Required value |
|---|---|
| File size | 19,118 bytes |
| SHA-256 | `93112caa267e5d79cd8bc26acfd6cda5a1a6b5a682ab7594b262dde510edba21` |
| Padded write/verification range | `0x0000–0x4BFF` (19,456 bytes) |
| Expected runtime identity | `28DE:1142 / Steam Controller` |

Do not substitute a Watchman image or an arbitrary backup as the restoration image.

## Before touching the device

* Exit Steam and SteamVR completely. Disconnect other receivers and VR hardware; leave only the intended dongle.
* Keep reliable USB power. Do not unplug, move, or reset the receiver during an operation.
* Record its physical USB location in Windows Device Manager. Serial numbers may be missing, and HID paths change after mode switches.
* Enumeration does not prove physical identity. Recheck the USB location after every transition; never blindly select the first listed device.
* If the device may be stuck in an interrupted page-data transfer, **do not send more commands or rerun flashing**. The normal reader assumes an idle bootloader. Preserve logs and investigate its state first.

## PowerShell walkthrough

Run from the directory containing the downloaded EXE. These are separate, deliberate steps, not an unattended recovery script.

### 1. Inspect the local firmware and list devices

```powershell
$tool = (Resolve-Path '.\SteamController-Dongle-Flash.exe').Path
$firmware = 'C:\Program Files\Steam\controller_base\d0ggle.bin'
& $tool --version
& $tool inspect-firmware --firmware $firmware
& $tool list
```

`inspect-firmware` is offline-only. `list` enumerates supported HID devices without sending Feature reports. Running the EXE without a subcommand also lists devices.

| VID:PID | Meaning |
|---|---|
| `28DE:2100 / 2101 / 2102` | Watchman runtime |
| `28DE:1142` | Steam Controller runtime |
| `28DE:1042 / 1043` | Bootloader |

Copy the **complete** `path_b64` from the intended device. A Steam Controller runtime exposes several interfaces: select **interface 1 / `MI_01`** for mode entry. Bootloader requires interface 0 or unknown; the tool validates descriptors before sending reports.

### 2. Enter bootloader — may erase page 0

Skip this step if the intended device is already in bootloader.

```powershell
$runtimePath = '<PASTE_VERIFIED_RUNTIME_PATH_B64>'
& $tool enter-bootloader --path-b64 $runtimePath `
  --confirm-mode-switch --accept-flash-modification
& $tool list
```

**The mode command is not guaranteed non-destructive.** A disconnect error such as Windows error 31 may occur even when the switch worked. Do not resend it blindly: enumerate and verify the new bootloader at the same physical USB location.

Stock PID mappings are not a guarantee: a converted Watchman can retain bootloader PID `1042`, and other combinations are possible. `--wait-seconds` can identify a candidate, but does not prove it is the same physical device or automatically flash it.

Copy the **new** bootloader `path_b64`; never reuse the runtime path:

```powershell
$bootPath = '<PASTE_VERIFIED_BOOTLOADER_PATH_B64>'
```

### 3. Optional: save two full main-Flash snapshots

```powershell
New-Item -ItemType Directory -Force .\backups | Out-Null
$backupDir = ".\backups\before-$(Get-Date -Format yyyyMMdd-HHmmss)"
& $tool dump --path-b64 $bootPath --output $backupDir --length 0x8000
```

This requests only version/half-selection/block-read operations. It reads 32 KiB twice and saves `pass1.bin`, `pass2.bin`, `session.json`, and `events.jsonl`. Each output directory must be **new** and its parent must exist.

These are **post-mode-entry main-Flash snapshots**, not whole-chip/pre-switch backups; InfoPage is excluded. Two identical reads do not prove the absence of read protection. Suspicious reads or differing passes require investigation, not an automatic retry.

### 4. Restore Steam Controller firmware

```powershell
New-Item -ItemType Directory -Force .\sessions | Out-Null
$sessionDir = ".\sessions\restore-$(Get-Date -Format yyyyMMdd-HHmmss)"
& $tool flash-steam-controller --path-b64 $bootPath `
  --firmware $firmware --output $sessionDir `
  --confirm-flash --reset-after-verify
```

The tool:

1. Verifies the fixed firmware hash before HID access.
2. Backs up `0x0000–0x4BFF` twice; refuses writes on differing or suspicious backups.
3. Processes pages `2–37`, an optional **complete eight-block safety-jump page**, then pages `1, 0`. Matching pages are skipped. Each written page is read back.
4. Reads and compares the entire padded application range before allowing reset.

It does not intentionally write `0x4C00–0x7FFF`, replace the bootloader, unlock Flash, or provide arbitrary-image writing. Firmware-end padding is `FF`. Without `--reset-after-verify`, it stays in bootloader after successful verification.

### 5. Check the result

```powershell
& $tool list
```

Confirm `28DE:1142 / Steam Controller` on the same USB location. The tested receiver exposes interfaces 0–4. Only then reopen Steam and test pairing/input yourself.

**Do not enter bootloader again just to verify:** that may erase the restored page 0 again.

Reset can disconnect before its completion acknowledgement. Exit code 4 / `verified_reset_unconfirmed` means the application readback passed but reset completion was not acknowledged. Check enumeration independently; do not reflash or resend reset merely because of this status.

## Commands and status

```powershell
& $tool --help
& $tool enter-bootloader --help
& $tool flash-steam-controller --help
```

| Exit code | Meaning |
|---|---|
| `0` | Requested operation completed; not a proof of wireless functionality |
| `2` | Failure; stop and preserve logs |
| `3` | Two dump passes match but contain suspicious patterns |
| `4` | Application verified, reset completion unconfirmed |
| `130` | Cancelled; no automatic recovery/reset |

`--timeout-ms` defaults to 3000 (range 100–60000) for protocol completion markers, not a hard deadline on Windows HID calls. Ctrl+C requests cancellation at the next protocol checkpoint; it cannot undo writes.

## Validation and limitations

The underlying corrected implementation passed these tests on **one spare SteamController 2015 receiver**, bootloader `19.0 / 1042`:

* Native Valve updater converted SC to `2101 / Watchman Dongle`; this Rust implementation restored SC with full application readback and runtime enumeration.
* SC written by Rust was written again with the same image; only mode-entry-modified page 0 needed rewriting, and 37 matching pages were skipped.
* The complete eight-block safety-jump branch was exercised on hardware. A previous single-block implementation failed; it is not used here.

The published package removes an incident-specific manual recovery helper and starts its public version at **1.0.0**. Offline tests use synthetic data/mock transports, not bundled firmware or real USB devices.

No general hardware compatibility guarantee, wireless pairing/input test, InfoPage backup, or automatic unbricking is provided. Neither backup consistency nor runtime enumeration establishes full device functionality.

## Build from source

Use Windows x64 with stable Rust, the MSVC C++ build tools, and Windows SDK:

```powershell
git clone https://github.com/Sonic853/SteamController-Dongle-Flash.git
cd SteamController-Dongle-Flash
cargo fmt --all -- --check
cargo test --release --locked --target x86_64-pc-windows-msvc
cargo clippy --locked --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo build --release --locked --target x86_64-pc-windows-msvc
```

Output: `target\x86_64-pc-windows-msvc\release\steamcontroller-dongle-flash.exe`. `.cargo/config.toml` enables static CRT; `hidapi` uses `windows-native`. Run Cargo from the repository root so this configuration is loaded.

GitHub Actions checks formatting, runs offline tests/Clippy, builds Windows x64, and uploads build artifacts. Pushing a tag matching `v<Cargo.toml version>` (initially `v1.0.0`) publishes the tested EXE, SHA-256 file, and license as a GitHub Release. CI never flashes hardware and does not need firmware.

## License

[MIT](LICENSE). Valve firmware is not part of this repository or covered by its license. Steam, SteamVR, Steam Controller, and Watchman names belong to their respective owners; this is an independent project, not an official Valve tool.
