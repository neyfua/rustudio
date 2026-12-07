//! Shared library (`cdylib`) entry point for the Android `.apk` bundle (`tools/android/`).
//!
//! `android-activity`'s `native-activity` backend exports `ANativeActivity_onCreate`,
//! spawns the Rust thread, and calls `android_main(app)`. We initialize the JNI
//! bridge (`rustudio_core::android_ffi`), diagnostic logging (teed to both
//! `logcat` and external `Logs/`), and early-release telemetry before handing
//! `app` to `rustudio::run_android`.

#![cfg(target_os = "android")]

use std::path::PathBuf;

use android_activity::AndroidApp;

#[global_allocator]
static ALLOC: rustudio_core::profiler::alloc::CountingAlloc =
    rustudio_core::profiler::alloc::CountingAlloc;

#[no_mangle]
pub fn android_main(app: AndroidApp) {
    rustudio_core::profiler::alloc::CountingAlloc::mark_installed();
    rustudio_core::profiler::set_build(option_env!("RUSTUDIO_GIT_SHA").unwrap_or(""));

    let files_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/rustudio"));
    let cache_dir = files_dir
        .parent()
        .map(|p| p.join("cache"))
        .unwrap_or_else(|| files_dir.join("cache"));
    let resource_dir = files_dir.join("resources");

    let _ = std::fs::create_dir_all(&files_dir);
    let _ = std::fs::create_dir_all(&cache_dir);

    // Ensure `HOME` / XDG fallbacks point to app-private writable storage.
    // SAFETY: called once on the single startup thread before worker threads spawn.
    unsafe {
        std::env::set_var("HOME", &files_dir);
        std::env::set_var("TMPDIR", &cache_dir);
    }

    // SAFETY: `vm_as_ptr` and `activity_as_ptr` are valid for the lifetime of `AndroidApp`.
    unsafe {
        rustudio_core::android_ffi::init(
            app.vm_as_ptr(),
            app.activity_as_ptr(),
            files_dir,
            cache_dir,
            resource_dir,
        );
    }

    // Initialize diagnostics first so `DiagnosticLogger` owns the global logger
    // and tees every record to Android `logcat`, `Android/data/.../files/Logs/`,
    // and early-release auto-telemetry.
    rustudio_core::diagnostics::init();
    rustudio_core::android_telemetry::init(
        env!("CARGO_PKG_VERSION"),
        option_env!("RUSTUDIO_GIT_SHA").or(option_env!("RUSTUDIO_GIT")),
    );

    log::info!(
        target: "rustudio::android",
        "Starting Rustudio Android (sid={}, test_loop={})",
        rustudio_core::android_telemetry::session_id(),
        rustudio_core::android_ffi::is_test_loop(),
    );

    match rustudio::run_android(app) {
        Ok(()) => {
            log::info!(target: "rustudio::android", "Rustudio Android exited cleanly");
            rustudio_core::android_telemetry::flush_now();
        }
        Err(error) => {
            log::error!(target: "rustudio::android", "Rustudio Android startup or event loop failed: {error}");
            rustudio_core::android_telemetry::flush_now();
            let mut body = format!("Rustudio could not start:\n\n{error}");
            if let Some(log_path) = rustudio_core::diagnostics::path() {
                body.push_str(&format!("\n\nDiagnostic log:\n{}", log_path.display()));
            }
            rustudio_core::android_ffi::alert("Rustudio failed to start", &body);
        }
    }
}
