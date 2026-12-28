//! Mobile session and compressed-video bindings. Decoding belongs to the native shell.
mod delivery;
mod session;
mod store;
mod types;
pub use delivery::FfiSessionConsumer;
pub use session::FfiSessionClient;
pub use store::FfiKnownHostStore;
pub use types::*;

uniffi::setup_scaffolding!();

// Tokio's multi-thread scheduler needs pow(). Resolve it from the NDK archive
// when linking the Android shared object, without bundling it into Rust rlibs.
#[cfg(target_os = "android")]
#[link(name = "m", kind = "static", modifiers = "-bundle")]
extern "C" {}
