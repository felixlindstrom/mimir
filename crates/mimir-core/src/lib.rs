//! Shared types for every mimir component: the data model, the client <-> daemon
//! protocol and the config file. No UI and no async runtime, so any frontend can use it.

pub mod config;
pub mod config_edit;
pub mod factory;
pub mod hub;
pub mod model;
pub mod protocol;
pub mod usage;
