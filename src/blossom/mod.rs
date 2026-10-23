//! Blossom blob retention.
//!
//! Retains the Blossom blobs referenced by events this relay serves, by
//! adding the relay's dedicated keeper key as an owner on one keeper server,
//! and releases them when the last reason to keep them ends. See
//! `docs/explanation/blossom-retention-design.md` for the model and
//! `docs/explanation/blossom-retention-module.md` for this module's design.
//!
//! Relay types never appear here: the integration passes events and the
//! context it resolved, and the module talks to the keeper server only
//! through the `BlossomServer` trait.

pub mod extract;
pub mod index;
pub mod limiter;
pub mod policy;
pub mod retain;
pub mod server;
pub mod types;

pub use extract::Extractor;
pub use types::*;
