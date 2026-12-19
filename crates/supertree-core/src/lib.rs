#![cfg_attr(rustfmt, rustfmt::skip)]
#[macro_export]
macro_rules! kv_load_self {
    ($path:expr; $($field:ident : $conv:expr),+ $(,)?) => {{
        assert!($path.is_absolute());
        let pairs = $crate::util::kv_read($path)?;
        Ok(Self { $($field: $conv(&pairs, stringify!($field))?),+ })
    }}; }

#[macro_export]
macro_rules! kv_save {
    ($path:expr; $($key:expr => $value:expr),+ $(,)?) => {{
        assert!($path.is_absolute());
        $crate::util::kv_write($path, &[$(($key, ($value).to_string())),+])
    }}; }

#[macro_export]
macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => { if !$cond { return $crate::util::fail(format!($($arg)*)); } };
}

pub mod backend; pub mod checkpoints; pub mod clone; pub mod gc;
pub mod git; pub mod golden; pub mod hooks; pub mod local;
pub mod lock; pub mod macos_image; pub mod maintenance; pub mod model;
pub mod pool; pub mod repo; pub mod service; pub mod task;
pub mod trash; pub mod tui; pub mod util;
