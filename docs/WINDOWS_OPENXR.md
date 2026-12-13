# Windows OpenXR / D3D11 port

Status reviewed 2026-10-14. This branch builds a Windows x64 OpenVR-to-OpenXR
runtime. The current macOS target is Alyx under CrossOver Wine/DXMT, through
`macos-wine-xr`'s in-process `wineopenxr` bridge to native Monado.

```text
Alyx → Valve openvr_api.dll → xrizer bin/vrclient_x64.dll
     → Windows OpenXR loader → wineopenxr → native Monado / PS VR2
```

The DLL also exports a drop-in OpenVR API, but the current Alyx runner preserves
Valve's original `openvr_api.dll` and selects xrizer with `VR_OVERRIDE`. It places
the Windows `openxr_loader.dll` beside `hlvr.exe`. The bridge owns D3D11-to-Metal
resource adaptation; xrizer does not implement Metal or IOSurface transport.

Windows production sessions start on a temporary D3D11 device and restart on
the game's device when the first DirectX texture arrives. The ordinary submit
path copies OpenVR texture bounds into stereo OpenXR array images. The new stage
path decodes OBJ/PNG/TGA/DDS assets and draws a loading diorama; it uses a private deferred
context, cached shaders/RTVs and a bounded asynchronous asset loader. See
[the follow-up](ALYX_REVIEW_FOLLOWUP.md) for validation and remaining limits.

## Build

Install MinGW, Rust's `x86_64-pc-windows-gnu` target and `glslc`, then run:

```sh
XRIZER_VERSION=macos-dev cargo xbuild --locked --release \
  --target x86_64-pc-windows-gnu --no-default-features
```

Use the Rust toolchain that actually contains the Windows target. On this Mac,
Homebrew `rustc` and the rustup compiler have separate standard-library trees;
set `RUSTC` to the rustup toolchain's compiler when using Homebrew cargo. Bindgen
also needs the installed MinGW C++ include paths on macOS. Runtime outputs are
`target/x86_64-pc-windows-gnu/release/bin/vrclient_x64.dll` and
`target/x86_64-pc-windows-gnu/release/openvr_api.dll`.

## Evidence and remaining limits

The [Windows OpenXR workflow](https://github.com/NikNakk/xrizer/actions/runs/35930876849)
passes for committed baseline `655d448`. It cross-builds on Ubuntu, compiles the
Windows tests with `--no-run`, verifies exported symbols and uploads DLLs; it
does **not** execute Windows unit tests. The
[Linux regression workflow](https://github.com/NikNakk/xrizer/actions/runs/35930876864)
fails three input tests. The local Wine suite reproduces the same three failures.

The baseline's initial graphics restart deadlocked on a recursive session read.
The correction and subsequent cleanup are committed locally. The fixture defects
behind the three baseline input failures are repaired: local Linux tests pass
96 unit and 2 integration tests; the Windows/Wine cleanup suite passes 96 tests
with 2 ignored. Strict Windows and Linux Clippy checks pass. These local results
do not imply that a new remote CI run has passed.

Later commits through `1eb76cd` correct display-frequency fallback units, HMD
naming and successful property error reporting. User-operated Alyx gameplay with
that combined code is recorded in Monado's
`doc/macos-steamvr-keyed-ownership-followup.md`, including 45% scale at 120 Hz
and auto-fidelity behavior. Frame pacing and GPU cost remain under investigation.

The runtime now reports measured CPU phases and nonblocking D3D11 timestamp
samples, preserves timing history, rejects unsupported copy formats, bounds
image waits and returns frame-path failures rather than panicking. This does not
provide native compositor GPU telemetry or automatic session recovery. Some
inherited initialization/teardown paths still panic on errors. Temporary device
creation still uses the default adapter rather than the runtime's required LUID.
The direct launcher defaults to manual fidelity; auto-fidelity was explicitly
enabled for later hardware experiments. See the follow-up for exact limits.

## Win32 OpenVR client

For a 32-bit process such as HL2 VR's hl2.exe, install the i686 MinGW C++
toolchain with DWARF exception handling, libclang, glslc and the Rust target.
Use the same locked build as x64 with the i686 target.

```sh
rustup target add i686-pc-windows-gnu
export PATH="$(dirname "$(rustup which cargo)"):$PATH"
export BINDGEN_EXTRA_CLANG_ARGS_i686_pc_windows_gnu="$(i686-w64-mingw32-g++ -E -x c++ -v /dev/null 2>&1 |
    awk '/^ .*\/i686-w64-mingw32\/include/{printf "-isystem %s ",$1}')"
XRIZER_VERSION=win32-dev cargo xbuild --locked --release \
    --target i686-pc-windows-gnu --no-default-features
```

If Homebrew MinGW provides only SJLJ unwinding, set
`CARGO_TARGET_I686_PC_WINDOWS_GNU_RUSTFLAGS=-Lnative=/path/to/dwarf/lib`
to a directory containing the i686 DWARF libgcc_eh.a before building.
The local test used Debian bookworm's gcc-mingw-w64-i686-posix archive.

Copy `target/i686-pc-windows-gnu/release/bin/vrclient.dll` beside
`vrclient_x64.dll` in the OpenVR runtime. Keep the game's openvr_api.dll.
The client uses thiscall for virtual methods, stdcall for FnTable functions
and cdecl for exported OpenVR entry points. Panic diagnostics go to the
xrizer log because miniquad 0.4.8 cannot build its Win32 error dialog.

The game also needs a 32-bit openxr_loader.dll and an OpenXR runtime
registered for 32-bit processes. The x64 Wine bridge alone cannot serve
this client. A successful VR_IsHmdPresent call verifies discovery only.
