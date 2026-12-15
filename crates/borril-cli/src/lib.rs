//! The `borril` command: a terminal chat interface for Borril agents.
//!
//! The interface runs the Borril runtime in its own process. An agent defined in Python
//! is loaded by a Python child that becomes the runtime's only wire peer and serves the
//! agent's tools; an agent defined in JSON, or the built-in personal agent, needs no
//! Python at all.

pub mod agent_file;
pub mod agents;
pub mod cli;
pub mod editor;
pub mod history;
pub mod host;
pub mod identity;
pub mod sanitize;
pub mod screen;
pub mod status;
pub mod terminal;
pub mod ui;
