//! The two tools the runtime ships with: `memory`, so a model can keep what it
//! learns, and `http_request`, so it has something to learn from. Everything
//! else comes from plugins.
//!
//! Both treat the model as an adversary. Its arguments say what it wants;
//! where data may go, who may see it and how far it can be trusted are set by
//! the runtime.

#![deny(clippy::string_slice, clippy::indexing_slicing)]

mod calculate_tool;
mod clamp;
mod http;
mod job_history_tool;
mod memory_tool;
mod tools_list_tool;

pub use calculate_tool::CalculateTool;
pub use http::{
    AddressGuard, Credential, HttpConfig, HttpConfigError, HttpRequestTool, MAX_BODY_CHARS, Method,
    readable_text,
};
pub use job_history_tool::JobHistoryTool;
pub use memory_tool::MemoryTool;
pub use tools_list_tool::ToolsListTool;
