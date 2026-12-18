#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use supertree_core::backend::Backend;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("supertree supports macOS and Linux");

pub fn backend() -> Box<dyn Backend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacBackend)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend::new())
    }
}
