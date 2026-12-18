#![forbid(unsafe_code)]

pub mod agent;
pub mod cancel;
pub mod config;
pub mod context;
pub mod event;
pub mod loopdetect;
pub mod message;
pub mod prompt;
pub mod session;
pub mod state;
pub mod telemetry;

pub const PRODUCT_NAME: &str = "spackle";
pub const DEFAULT_MODEL: &str = "qwen3.8-27b-local";
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080";

pub use event::{AgentEvent, EventKind};
pub use state::AgentState;
pub use telemetry::TurnTelemetry;
