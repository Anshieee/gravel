# Workbench mobile

A touch-first, fully-Rust native client for a Workbench host, built on
`eframe`/`egui` 0.33.3 (the same stack as the desktop client in
`../src/bin/workbench-desktop.rs`, whose transport/security rules this
package mirrors). It is an **independent package**: it lives entirely in
`mobile/`, has its own `Cargo.toml`/`Cargo.lock`, and talks to the host
only over the HTTP JSON API. It never runs agents locally and never
touches the host database.

Screen flow (single column, large touch targets, no hover/keyboard-only
path to any action):

```
Connection / profile ──► Projects ──► Threads (per project or all) ──► Thread transcript
  server URL, profile      tap a project     tap a thread              approvals, queued prompts,
  name, pairing code,                                      message composer, Send / Cancel run
  or existing token
Projects also links to Issues, Archived threads, Usage, Workflows and
Settings; a thread links to Diff, Files (read-only), Terminal (one-shot
commands) and Pull requests (read-only).
```

## API surface used (only these)

| Method & path | Purpose |
|---|---|
| `GET /api/v1/providers` | Provider availability (Connection screen) |
| `GET /api/v1/projects` | Project list |
| `GET /api/v1/threads` | Thread list (server defaults `archived=false`) |
| `GET /api/v1/threads/{id}` | Snapshot: thread, messages, runs, queue, approvals |
| `POST /api/v1/threads/{id}/send` | `{prompt}` → accepted run/queue id |
| `POST /api/v1/threads/{id}/cancel` | Cancel the running agent |
| `POST /api/v1/threads/{id}/approval` | `{request_id, approved}` |
| `POST /api/v1/auth/pair/redeem` | `{code, access?}` → `{token, id, access}` |
| `GET /api/v1/threads?archived=true`, `POST /api/v1/threads/{id}/archive` | Archived threads list + restore |
| `GET /api/v1/threads/{id}/git` | Diff screen (status/diff/log text) |
| `GET /api/v1/threads/{id}/files?path=&file=` | File browser (directory listing or one text file, read-only) |
| `POST /api/v1/threads/{id}/terminal` | One-shot terminal command |
| `GET /api/v1/threads/{id}/forge`, `…/forge/pull-requests` | Pull requests screen (read-only) |
| `GET /api/v1/workflows/definitions` | Workflow definitions + problems (read-only) |
| WS `server.getConfig` | Settings summary (environment, workflows gate, keybinding count) |

Project/thread **creation is intentionally out of scope** for this
client (no such endpoints are called); create them on the host with the
web/desktop/CLI client, then drive them from here. Pairing codes come
from the host's Device access page (`/access`, 10-minute codes); see the
host's `docs/user/remote-access.md` for the wider remote-access model.

## Security & transport rules

- Server URL must be **HTTPS**, or **plain HTTP only to a loopback host**
  (`localhost`, `127.0.0.0/8`, `::1`) — e.g. an `adb reverse` or SSH
  tunnel landing on this device. Credentials embedded in the URL are
  rejected; paths/queries are stripped to the origin.
- Tokens and pairing codes go in **password fields**, are sent as a
  `Bearer` header or JSON body field — **never in a URL** — and are
  validated (printable ASCII, bounded length) before any request. A
  pairing response token must match `wbd_` + 64 hex or nothing is saved.
- **Redirects are never followed** (`reqwest` `Policy::none()`), so a
  token cannot leak to a redirect target; response bodies are read
  streaming with an 8 MiB cap; prompts are capped at the server's
  60,000-byte limit.
- The paired/entered token is persisted only in an **app-private file**
  (`access-token`, mode `0600`, directory `0700` where supported; the
  non-secret profile — URL, label, device id, access — in
  `profile.json`). It is never logged. **Forget** (two taps) deletes
  both files; a saved token the server rejects with 401 is cleared
  automatically (the URL profile is kept for re-pairing).
  *Honest limit:* this is private file storage, **not** Android Keystore
  or iOS Keychain. Hardening to platform key storage is future work and
  would need the platform SDKs.
- TLS uses bundled WebPKI roots. **Custom-CA servers** (e.g. a private
  tailnet CA installed in Android settings) are therefore **not**
  trusted yet — use a publicly trusted HTTPS endpoint for remote hosts.
- Read-only sessions (`access == "read-only"`) disable Send/Cancel/
  approvals in the UI; the server enforces this independently (403).

## Concurrency / backpressure

The egui thread only renders intent. All network work runs on a Tokio
runtime owned by the app and reports back over a **bounded**
`sync_channel` (capacity 32). Each request kind is single-flight
(pending-key set), the transcript polls every 2 s while a run is active
(5 s idle), the thread list every 10 s, and a generation counter drops
results from a superseded connection. A slow server cannot pile up
duplicate requests, and the UI never blocks on the network.

## Building & verifying on a host (the verified path)

Use the **shared workspace target dir** — do not create `mobile/target/`:

```sh
export PATH="$HOME/zigwork/bin:$HOME/.cargo/bin:$PATH"   # zig cc + cargo (this machine)
export CARGO_TARGET_DIR=/home/t3code/.t3/projects/t3-rust/target

cargo test  --offline --manifest-path mobile/Cargo.toml   # 8 unit + 4 stub-server behaviour tests
cargo build --offline --manifest-path mobile/Cargo.toml   # host binary (phone-sized window)
$CARGO_TARGET_DIR/debug/workbench-mobile --check-config   # validate URL, no window needed
WORKBENCH_URL=https://your-host.example $CARGO_TARGET_DIR/debug/workbench-mobile --check-config
```

`--check-config` exits `0` for an acceptable URL and `2` with the reason
for a rejected one (e.g. plain HTTP to a LAN address). The GUI itself
needs a display to run interactively; headless verification is via the
test suite + `--check-config`.

Environment: `WORKBENCH_URL` (initial server URL), `WORKBENCH_MOBILE_HOME`
(session dir override; host default is the `WorkbenchMobile` data dir).

### What was compiled and verified here

- **Host Linux (aarch64, zig `cc` linker): compiled and tested.**
  `cargo test --offline` — 12/12 pass (URL/credential/prompt/session-store
  unit tests, plus behaviour tests against a stub HTTP server covering
  every endpoint above, bearer header, pairing bodies, redirect refusal,
  and bad-token rejection before any request). `cargo build` succeeds and
  `--check-config` smoke checks pass (accept loopback/default, reject
  remote plain HTTP).
- **Android: NOT compiled here.** No Android SDK/NDK and no
  `aarch64-linux-android` Rust std are installed in this environment, and
  none were downloaded. The packaging inputs are provided and the entry
  point follows winit 0.30's documented `android_main`/`NativeActivity`
  shape, but treat the first on-device build as unverified until run.
- **iOS: NOT compiled here.** No macOS/Apple SDK exists in this
  environment. The entry point is fully Rust (`src/main.rs` →
  `workbench_ios_main` → `eframe::run_native`, which drives winit's
  `UIApplicationMain`); packaging is documented below but unverified.

## Android packaging (requires SDK tooling you install)

Uses **`NativeActivity` via winit's re-exported `android-activity`**
(`eframe` feature `android-native-activity`) — no Java/Kotlin and no
GameActivity/Maven fetch. Inputs:

- `AndroidManifest.xml` — launcher activity, `android.app.lib_name` =
  `workbench_mobile` (must match `[lib] name` in `Cargo.toml`),
  INTERNET permission, `res/xml/network_security_config.xml` (cleartext
  denied except loopback, mirroring the app rule). Adjust `minSdkVersion`
  /`targetSdkVersion`, add launcher icons, and sign for release.
- `[lib] crate-type = ["cdylib", "rlib"]` so `libworkbench_mobile.so`
  can be loaded by `NativeActivity`.

Typical flow on a machine with the SDK/NDK installed (not run here):

```sh
rustup target add aarch64-linux-android
# cargo-apk (or your own APK assembly) with ANDROID_NDK_HOME / SDK set, e.g.:
cargo install cargo-apk        # once, on your build machine
cargo apk build --manifest-path mobile/Cargo.toml
```

Known Android limits to expect: soft-keyboard/IME behaviour with
`NativeActivity`+winit varies by Android version/OEM (GameActivity
would improve IME but requires the Java/Gradle toolchain this package
deliberately avoids); custom-CA TLS is not trusted (WebPKI roots only).

## iOS packaging (requires a Mac; fully-Rust entry)

The Rust entry in `src/main.rs` calls `workbench_mobile::workbench_ios_main()`.
winit drives `UIApplicationMain`, and eframe renders through wgpu and Metal.

```sh
# On macOS with Xcode installed:
rustup target add aarch64-apple-ios        # device; x86_64-apple-ios / aarch64-apple-ios-sim for simulator
cargo build --release --target aarch64-apple-ios --manifest-path mobile/Cargo.toml
# Package the resulting `workbench-mobile` executable as the .app's
# CFBundleExecutable together with ios/Info.plist (ATS: HTTPS only,
# loopback HTTP exception), then sign/notarize as usual.
```

`ios/Info.plist` is a starter (bundle id, orientations, ATS policy);
icons, signing, and App Store requirements are yours on the Mac. This
path requires verification with the Apple SDK on a simulator or device.

## Layout

```
mobile/
  Cargo.toml / Cargo.lock   independent package (eframe 0.33.3, reqwest+rustls, tokio)
  src/lib.rs                validation, API transport, session store, platform entries
  src/app.rs                touch UI + async command pump (single-flight, bounded channel)
  src/main.rs               host binary; iOS Rust entry; Android cdylib entry is in lib.rs
  tests/behavior.rs         stub-server behaviour tests (real sockets, no GUI)
  AndroidManifest.xml, res/xml/network_security_config.xml
  ios/Info.plist
```
