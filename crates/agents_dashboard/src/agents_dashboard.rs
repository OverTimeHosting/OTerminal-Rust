//! OTerminal: the Agents dashboard.
//!
//! A live view of every Claude Code thread in the app (all project tabs and
//! windows, agent panel and Claude tabs alike): its status, current activity,
//! the tree of sub-agents it spawned (and theirs), workflows with their
//! phases, and the background commands it left running. See [`model`] for
//! what the Claude Code ACP adapter exposes and how it is interpreted.
//!
//! Also the Claude Code tab: the Claude Code consoles running in terminals,
//! see [`claude_sessions`].

pub mod claude_sessions;
mod dashboard;
pub mod model;
mod sessions_dashboard;
mod status_item;
pub mod store;

use gpui::{App, actions};
use terminal_view::terminal_panel::TerminalPanel;
use workspace::Workspace;

pub use dashboard::AgentsDashboard;
pub use sessions_dashboard::ClaudeSessionsDashboard;
pub use status_item::{AgentsStatusItem, ClaudeSessionsStatusItem};
pub use store::{AgentsStore, ThreadSnapshot};

actions!(
    agents_dashboard,
    [
        /// Opens the Agents dashboard: every Claude Code thread across project
        /// tabs and windows, with its sub-agents and background commands.
        Open,
        /// Opens the Claude Code tab: every Claude Code console open in
        /// OTerminal.
        #[action(deprecated_aliases = ["agents_dashboard::OpenRemoteControl"])]
        OpenClaudeSessions,
        /// Starts a new Claude Code console in this project's terminal panel.
        #[action(deprecated_aliases = ["agents_dashboard::NewRemoteControlSession"])]
        NewClaudeSession
    ]
);

pub fn init(cx: &mut App) {
    store::init(cx);
    claude_sessions::init(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &Open, window, cx| {
            AgentsDashboard::deploy(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &OpenClaudeSessions, window, cx| {
            ClaudeSessionsDashboard::deploy(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &NewClaudeSession, window, cx| {
            TerminalPanel::new_claude_code_console(workspace, window, cx);
        });
    })
    .detach();
}
