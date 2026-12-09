//! Host binary for the portable Workbench mobile app.
//!
//! On Android this binary is unused (the cdylib entry point in `lib.rs`
//! is). On iOS the binary entry point below calls the Rust
//! `workbench_ios_main` directly; winit invokes `UIApplicationMain`.
//! On a development machine this binary is the host harness: it runs the
//! exact same touch UI in a phone-sized window, and `--check-config`
//! validates the configured server URL without opening a window.

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "workbench-mobile — touch-first Workbench client\n\
             \n\
             Usage:\n\
             \x20 workbench-mobile              open the mobile UI (phone-sized window)\n\
             \x20 workbench-mobile --check-config\n\
             \x20                                 validate WORKBENCH_URL / the default and exit\n\
             \n\
             Environment:\n\
             \x20 WORKBENCH_URL            initial server URL (HTTPS, or HTTP loopback only)\n\
             \x20 WORKBENCH_MOBILE_HOME    session storage directory override"
        );
        return;
    }
    if args.iter().any(|a| a == "--check-config") {
        let raw = std::env::var("WORKBENCH_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| workbench_mobile::DEFAULT_SERVER_URL.to_owned());
        match workbench_mobile::validate_server_url(&raw) {
            Ok(origin) => {
                println!("OK: server origin = {origin}");
                println!(
                    "session dir = {:?}",
                    workbench_mobile::default_session_dir()
                );
            }
            Err(message) => {
                eprintln!("ERROR: {message}");
                std::process::exit(2);
            }
        }
        return;
    }
    if let Err(error) = workbench_mobile::run_desktop() {
        eprintln!("workbench-mobile failed to start: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "android")]
fn main() {}

/// iOS: fully-Rust entry. `cargo build --target aarch64-apple-ios` (on
/// macOS) produces this executable; package it with `ios/Info.plist` as
/// the app bundle's CFBundleExecutable. winit's `run_app` calls
/// `UIApplicationMain` internally — no Objective-C `main` is involved.
#[cfg(target_os = "ios")]
fn main() {
    workbench_mobile::workbench_ios_main();
}
