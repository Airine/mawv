pub mod activation;
pub mod audit;
pub mod config;
pub mod error;
pub mod git;
pub mod model;
pub mod rpc;
pub mod sandbox;
pub mod service;
pub mod state;

pub use error::{ErrorCode, MawvError, Result};
pub use service::MawvService;

pub const PROTOCOL_VERSION: &str = "mawv.v1";
