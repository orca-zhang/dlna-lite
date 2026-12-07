pub mod protocol;

#[cfg(feature = "server")]
pub mod catalog;
#[cfg(feature = "server")]
pub mod config;
#[cfg(feature = "server")]
mod discovery;
#[cfg(feature = "server")]
mod eventing;
#[cfg(feature = "native-abi")]
mod ffi;
#[cfg(feature = "server")]
mod index_watch;
#[cfg(feature = "server")]
mod metadata;
#[cfg(feature = "server")]
pub mod server;
pub use protocol::{Media, MediaDetails};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
