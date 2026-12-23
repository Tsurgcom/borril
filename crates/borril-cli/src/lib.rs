//! The `borril` command: a terminal chat interface for Borril agents.
//!
//! The interface runs the Borril runtime in its own process. An agent defined in Python,
//! TypeScript or JavaScript is loaded by a Python or Node.js child that becomes the runtime's
//! host and serves the agent's tools; an agent defined in JSON, or the built-in personal
//! agent, needs neither.
//! When another process already holds the agent's database, the interface attaches to that
//! process instead and shares its turns, approvals and tools.

pub mod agent_file;
pub mod agents;
pub mod background;
pub mod cli;
pub mod completions;
pub mod connect;
pub mod credentials;
pub mod dialog;
pub mod diff;
pub mod editor;
pub mod graphemes;
pub mod highlight;
pub mod history;
pub mod host;
pub mod identity;
pub mod input_history;
pub mod jsonl;
pub mod link;
pub mod markdown;
pub mod mention;
pub mod models;
pub mod picker;
pub mod preview;
pub mod sanitize;
pub mod screen;
pub mod shell_keys;
pub mod soup;
pub mod status;
pub mod terminal;
pub mod terminfo;
pub mod theme;
pub mod tmux;
pub mod transcript;
pub mod ui;
