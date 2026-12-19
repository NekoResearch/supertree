#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
use supertree_core::backend::Backend;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("supertree supports macOS and Linux");
#[cfg(target_os = "macos")]
#[rustfmt::skip]
pub fn backend() -> Box<dyn Backend> { Box::new(macos::MacBackend) }
#[cfg(target_os = "linux")]
#[rustfmt::skip]
pub fn backend() -> Box<dyn Backend> { Box::new(linux::LinuxBackend::new()) }
