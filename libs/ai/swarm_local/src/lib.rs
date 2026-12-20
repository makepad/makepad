#![forbid(unsafe_code)]
//! Multi-GPU local coding and testing mini-swarm runner over `aihub`.
//!
//! Dispatches bounded, file-leashed coding tasks across a data-parallel fleet
//! of local LLM nodes using sticky-session routing, decode-slot headroom
//! balancing, shared prompt-prefix forwarding, a 5-tool coding loop, and
//! 2-cycle reasoning escalation (`low -> high -> HAND BACK`).

pub mod backend;
pub mod leash;
pub mod runner;
pub mod task;
pub mod tools;

pub use backend::{
    plan_allocations, BackendError, FleetSlotTracker, HubFleetBackend, HubFleetConfig,
    MockFleetNode, MockSwarmBackend, MockTurnHandler, MockTurnReply, NodePlanSummary,
    RecordedTurn, SlotAllocationPlan, SlotRoute, SwarmBackend, TaskPlanEntry, TurnRequest,
    TurnResponse,
};
pub use leash::{FileLeash, LeashError};
pub use runner::{DispatcherConfig, SwarmDispatcher};
pub use task::{
    load_tasks_from_file, parse_tasks_json, CheckOutput, FileEdit, RouteInfo, SwarmSummary,
    SwarmTask, TaskOutcome, TaskReport, DEFAULT_MAX_TURNS_PER_CYCLE, DEFAULT_MODEL_FAMILY,
};
pub use tools::{
    parse_model_action, strip_think_blocks, CheckRunner, ModelAction, ProcessCheckRunner,
    ToolCall, ToolDispatchResult, ToolExecutor,
};
