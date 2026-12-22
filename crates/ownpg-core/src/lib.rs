pub mod audit;
pub mod classify;
pub mod config;
pub mod connect;
pub mod databases;
pub mod engine;
pub mod error;
pub mod hash;
pub mod identity;
pub mod local_network;
pub mod render;
pub mod secrets;
pub mod server;
pub mod shape;
pub mod skill;
pub mod tool_specs;
pub mod tool_summaries;
pub mod tools;

pub use classify::statement_count;
pub use config::{Environment, Mode, Settings};
pub use error::{Error, ErrorId, ExitClass, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
