//! Ratspeak domain types, emitter trait, and errors. No Tauri, SQLite, or RNS.

pub mod agreement;
pub mod alloc;
pub mod bluetooth_peer;
pub mod channel_share;
pub mod config;
pub mod delivery;
pub mod emitter;
pub mod errors;
pub mod message_preview;
pub mod names;
pub mod paper;
pub mod radio;
pub mod room;
pub mod session;
pub mod types;
pub mod version;

pub use emitter::{EmitError, EmitEvent, Emitter, NoopEmitter};
pub use errors::CoreError;
pub use names::default_display_name;
pub use types::{LXMF_DELIVERY_APP_NAME, LXMF_PROPAGATION_APP_NAME, hex_to_array16};
pub use version::display_version;

/// Goes before a challenge an app's secure hardware signs to open the lock, so
/// that key's signature means nothing else.
pub const APP_LOCK_PROOF: &[u8] = b"ratspeak app lock 1:";
