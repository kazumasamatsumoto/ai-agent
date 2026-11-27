//! 対話型CLIエージェントの共通基盤。

pub mod tool;
pub mod workspace;

pub use tool::{DynTool, Permission, PreparedCall, Tool, ToolError, ToolRegistry};
pub use workspace::{Workspace, WorkspaceError};
