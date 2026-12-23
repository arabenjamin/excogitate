//! Workflows: a fixed list of steps, each a tool or a sub-agent. A model can
//! choose what a step says, but not which steps run.
//!
//! A definition is checked completely before it can run: its shape, that each
//! tool and agent exists, each step's arguments against the tool's schema, and
//! that every reference points at something earlier. Each step goes through
//! dispatch, so it has a budget and a receipt like any other work.

#![deny(clippy::string_slice, clippy::indexing_slicing)]

mod answer;
mod definition;
mod engine;
mod instructions;
mod probe;
mod skill;
mod template;

pub use definition::{
    Agent, AgentMemory, AnswerShape, ContextSource, DEFAULT_CONTEXT_CHARS, ForEach,
    MAX_CONTEXT_CHARS, MAX_CONTEXT_SOURCES, MAX_ITEMS, MIN_CONTEXT_CHARS, Step, Workflow,
    check_agent, check_agent_sources, check_workflow,
};
pub use engine::{
    Engine, EngineLimits, RunOutcome, StepReport, StepStatus, WorkflowError, WorkflowRun,
    check_workflow_run,
};
pub use instructions::{Instructions, instructions};
/// The sources each agent's run may read; the memory tool reads it.
pub use memory::SourceChoices;
pub use probe::{ProbeRun, WorkflowProbe, workflow_harness};
pub use skill::{MAX_SKILL_CHARS, MAX_SKILLS, Skill, check_skills, with_skills};
pub use template::{TemplateError, references, render_text, render_value};
