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

/// Policy for the WebKitGTK DMA-BUF workaround: only NVIDIA on X11, and only
/// when the user did not choose a value explicitly. Kept pure so the CI test
/// suite can guard the conditions that fixed the v0.4.0 GBM EGL abort.
fn should_disable_dmabuf_renderer(nvidia_present: bool, wayland: bool, user_set: bool) -> bool {
    nvidia_present && !wayland && !user_set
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
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let user_set = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some();
    if should_disable_dmabuf_renderer(nvidia, wayland, user_set) {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
}

#[cfg(not(target_os = "linux"))]
fn prepare_linux_webkit_env() {}

#[cfg(test)]
mod tests {
    use super::should_disable_dmabuf_renderer;

    #[test]
    fn dmabuf_workaround_only_applies_to_x11_nvidia_without_override() {
        assert!(should_disable_dmabuf_renderer(true, false, false));
        assert!(!should_disable_dmabuf_renderer(false, false, false));
        assert!(!should_disable_dmabuf_renderer(true, true, false));
        assert!(!should_disable_dmabuf_renderer(true, false, true));
    }
}
