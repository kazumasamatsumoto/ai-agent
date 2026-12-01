//! 対話型CLIエージェントの共通基盤。

pub mod backend;
pub mod executor;
pub mod tool;
pub mod workspace;

pub use backend::{Backend, BackendError, BackendEvent, Interrupter, TokenUsage, TurnOutcome};
pub use executor::{ApprovalRequest, Approver, ToolExecutor, ToolOutput};
pub use tool::{DynTool, Permission, PreparedCall, Tool, ToolError, ToolRegistry};
pub use workspace::{Workspace, WorkspaceError};
