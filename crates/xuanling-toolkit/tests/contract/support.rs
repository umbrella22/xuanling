//! Shared fixtures for the contract suite.

use std::sync::OnceLock;

use xuanling_toolkit::{ToolkitConfig, ToolkitState};

/// One toolkit state for the whole contract binary, so ChangeSet ids and
/// session ids issued by one call resolve in the next, as they would for a
/// long-lived host. Tests that need isolation build their own state.
pub fn state() -> ToolkitState {
    static STATE: OnceLock<ToolkitState> = OnceLock::new();
    STATE
        .get_or_init(|| {
            ToolkitState::new(ToolkitConfig::new(
                std::env::temp_dir().join("xuanling-toolkit-contract-artifacts"),
            ))
        })
        .clone()
}
