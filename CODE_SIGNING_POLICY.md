# Code Signing Policy

## Free Code Signing
Free code signing for Windows release binaries (`rustrec.exe` and `rustrec-gui.exe`) is intended to be provided by [SignPath.io](https://signpath.io/), with certificates provided by the [SignPath Foundation](https://signpath.org/).

## Project Roles
- **Authors & Maintainers:** [trvrgmr](https://github.com/trvrgmr)
- **Committers & Reviewers:** [trvrgmr](https://github.com/trvrgmr)
- **Approvers (SignPath signing requests):** [trvrgmr](https://github.com/trvrgmr)

## Build Integrity
- Release binaries are compiled directly from public source code in this repository on **GitHub-hosted Windows runners** (`windows-latest`) via [`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml).
- Unsigned artifacts are uploaded with `actions/upload-artifact` and submitted directly to SignPath for signing.
- Third-party bundled binaries (`ffmpeg.exe`, `ffprobe.exe`) originate unmodified from official static builds by [Gyan.dev](https://www.gyan.dev/ffmpeg/builds/) and are not re-signed as RustRec code.

## Privacy Policy
RustRec does **not** transfer any user data, telemetry, crash reports, recordings, or configuration files to any external server. Everything runs strictly locally and offline on the user's machine.
