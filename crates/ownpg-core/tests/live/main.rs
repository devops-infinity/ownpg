#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::indexing_slicing,
    dead_code
)]

mod support;

mod answers;
mod asks;
mod calls;
mod connect;
mod ddl;
mod engine;
mod host;
mod http;
mod kept;
mod lifecycle;
mod moves;
mod ops;
mod pooler;
mod resources;
mod server;
mod ssh;
mod superuser;
mod write;
