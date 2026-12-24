// No console on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    // If this process was spawned as a transcription worker (hidden subcommand),
    // run inference and exit — BEFORE bringing up Tauri (see
    // docs/architecture/embedded-engine.md). In the app's normal flow, returns
    // None and continues.
    if let Some(code) = wren_lib::run_worker_if_invoked() {
        return code;
    }
    prepare_linux_webkit_env();
    wren_lib::run();
    std::process::ExitCode::SUCCESS
}


/// WebKitGTK >= 2.42 defaults to the DMA-BUF renderer. On X11 with the NVIDIA
/// proprietary driver, creating the GBM EGL display fails
/// (`Could not create GBM EGL display: EGL_NOT_INITIALIZED. Aborting...`) and
/// the settings window's web process aborts the app. The shared-memory renderer
/// works; an explicit user value is left untouched. X11-only: Wayland keeps the
/// default renderer.
#[cfg(target_os = "linux")]
fn prepare_linux_webkit_env() {
    let nvidia = std::path::Path::new("/proc/driver/nvidia/version").exists();
    if nvidia
        && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
    {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
}

#[cfg(not(target_os = "linux"))]
fn prepare_linux_webkit_env() {}
