//! Where the parts become one runtime: configuration, assembly, and the tools
//! it offers over MCP. A binary only calls [`main`] with its [`Program`]:
//! its name, its version and the plugins compiled into it.

#![deny(clippy::string_slice, clippy::indexing_slicing)]

mod admin;
mod archive;
mod assemble;
mod auth;
mod capability;
mod cli;
mod config;
mod connect;
mod definitions;
mod failures;
mod harness;
mod http;
mod jobs;
mod ledger;
mod mcp;
mod metrics;
mod retention;
mod route;
mod run;
mod schemas;

pub use archive::{
    ArchiveError, ChunkLine, Counts, DefinitionLine, FORMAT_VERSION, JobLine, LinkLine, Manifest,
    NoteLine, RecordLine, Source, SpendLine, TaskLine, WorkingLine, export, import, summary,
};
pub use assemble::{Plugins, Runtime, RuntimeError};
pub use auth::{
    CallerRole, CallerView, KeyList, KeyMade, KeyRequest, KeyView, PersonList, PersonRequest,
    PersonView, Role, Scope,
};
pub use cli::{Program, main};
pub use config::{
    Config, ConfigError, HarnessConfig, OnlyWhenAsked, RetentionConfig, Route, ServerConfig,
    SmallTalkUnless,
};
pub use connect::relay;
pub use harness::{PickArgs, Picked, ReviewArgs, ReviewResult};
pub use http::{
    ApiError, AttemptList, AttemptView, ChangeList, ChangeView, DefinitionList, DefinitionView,
    HoldList, HoldRequest, HttpError, JobList, JobStatusView, JobView, LessonList, OpenAiRequest,
    RunList, RunRequest, RunStarted, RunView, ToolFailureView, openapi_document,
};
pub use jobs::WorkflowArgs;
pub use lake::LakeTool;
pub use mcp::{ChatArgs, ChatReply, ToolEnvelope};
pub use metrics::{MAX_JOBS_COUNTED, MAX_VALUES, Metrics, MetricsSink, prefix_for};
pub use plugin_host::PluginsConfig;
pub use retention::Swept;
pub use run::{
    RunError, run_connect, run_export, run_health, run_import, run_lake, run_server, run_stdio,
};
pub use schemas::bundled_tool_schemas;
