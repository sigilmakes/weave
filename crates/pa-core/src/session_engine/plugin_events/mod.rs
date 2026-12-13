//! Session-local plugin event delivery.
//!
//! An active plugin declares producer sources and publishes attributed events
//! into its owning session. The row is canonical; the react/prompt wake is
//! best-effort and never journaled, so resume cannot re-fire a turn.

mod service;
mod types;

pub(crate) use service::redact_tokens;
pub use service::{
    wake_prompt, PluginEventWake, PluginEventWakeSink, PluginEvents, WeakPluginEvents,
};
pub use types::{
    PluginEventHandoff, PluginEventInput, PluginEventMedia, PluginEventMode, PluginEventReceipt,
    PluginEventSubscription, PLUGIN_EVENT_CUSTOM_TYPE, PLUGIN_EVENT_SUBSCRIPTION_CUSTOM_TYPE,
    PLUGIN_EVENT_WAKE_CUSTOM_TYPE,
};

pub(crate) use service::redact_value;
