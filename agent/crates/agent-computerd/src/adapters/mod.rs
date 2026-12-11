//! Platform desktop adapters. OS FFI is confined to this module tree.

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::sync::Arc;

use agent_computer::{DesktopPlatformAdapter, MockDesktopAdapter};

/// Selects the best available adapter for this host.
///
/// `--backend mock` forces the deterministic mock (tests / CI).
/// Default: native OS adapter when compiled for that target, otherwise mock.
pub fn select_adapter(backend: &str) -> Arc<dyn DesktopPlatformAdapter> {
    match backend {
        "mock" => Arc::new(MockDesktopAdapter::new()),
        "native" | "auto" => native_adapter(),
        other => {
            eprintln!("unknown backend `{other}`, falling back to mock");
            Arc::new(MockDesktopAdapter::new())
        }
    }
}

fn native_adapter() -> Arc<dyn DesktopPlatformAdapter> {
    #[cfg(windows)]
    {
        return Arc::new(windows::WindowsDesktopAdapter::new());
    }
    #[cfg(target_os = "macos")]
    {
        return Arc::new(macos::MacosDesktopAdapter::new());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return Arc::new(linux::LinuxDesktopAdapter::new());
    }
    #[cfg(not(any(windows, unix)))]
    {
        Arc::new(MockDesktopAdapter::new())
    }
}
