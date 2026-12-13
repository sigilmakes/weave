//! `plugin_events` wire handler: operator control plus the handoff-only
//! publisher ingress. Identity is resolved by the core event service from the
//! token; this layer never forwards a caller-supplied plugin or generation into
//! a publish.
use serde_json::Value;

use crate::protocol::{response_failure, response_success};
use crate::worker::Worker;

const COMMAND: &str = "plugin_events";

impl Worker {
    pub(crate) async fn handle_plugin_events(
        &self,
        payload: &Value,
    ) -> crate::protocol::DaemonResponse {
        if let Err(response) = self.require_created(COMMAND) {
            return response;
        }
        let Some(engine) = self.agent_engine.as_ref() else {
            return response_failure(
                None,
                COMMAND,
                "This session has no plugin event service",
                None,
            );
        };
        let Some(op) = payload.get("op").and_then(Value::as_str) else {
            return response_failure(None, COMMAND, "plugin_events requires op", None);
        };
        match op {
            "list" => match engine.plugin_event_list().await {
                Ok(value) => response_success(None, COMMAND, Some(value)),
                Err(error) => response_failure(None, COMMAND, &format!("{error:#}"), None),
            },
            "subscribe" => {
                let (Some(plugin), Some(source), Some(mode)) = (
                    payload.get("plugin").and_then(Value::as_str),
                    payload.get("source").and_then(Value::as_str),
                    payload.get("mode").and_then(Value::as_str),
                ) else {
                    return response_failure(
                        None,
                        COMMAND,
                        "subscribe requires plugin, source, and mode",
                        None,
                    );
                };
                let allow_media = payload.get("allowMedia").and_then(Value::as_bool);
                match engine
                    .plugin_event_subscribe(plugin, source, mode, allow_media)
                    .await
                {
                    Ok(subscription) => response_success(
                        None,
                        COMMAND,
                        Some(serde_json::to_value(subscription).unwrap_or(Value::Null)),
                    ),
                    Err(error) => response_failure(None, COMMAND, &format!("{error:#}"), None),
                }
            }
            "unsubscribe" => {
                let (Some(plugin), Some(source)) = (
                    payload.get("plugin").and_then(Value::as_str),
                    payload.get("source").and_then(Value::as_str),
                ) else {
                    return response_failure(
                        None,
                        COMMAND,
                        "unsubscribe requires plugin and source",
                        None,
                    );
                };
                match engine.plugin_event_unsubscribe(plugin, source).await {
                    Ok(subscription) => response_success(
                        None,
                        COMMAND,
                        Some(serde_json::to_value(subscription).unwrap_or(Value::Null)),
                    ),
                    Err(error) => response_failure(None, COMMAND, &format!("{error:#}"), None),
                }
            }
            "set_mode" => {
                let (Some(plugin), Some(source), Some(mode)) = (
                    payload.get("plugin").and_then(Value::as_str),
                    payload.get("source").and_then(Value::as_str),
                    payload.get("mode").and_then(Value::as_str),
                ) else {
                    return response_failure(
                        None,
                        COMMAND,
                        "set_mode requires plugin, source, and mode",
                        None,
                    );
                };
                let allow_media = payload.get("allowMedia").and_then(Value::as_bool);
                match engine
                    .plugin_event_set_mode(plugin, source, mode, allow_media)
                    .await
                {
                    Ok(subscription) => response_success(
                        None,
                        COMMAND,
                        Some(serde_json::to_value(subscription).unwrap_or(Value::Null)),
                    ),
                    Err(error) => response_failure(None, COMMAND, &format!("{error:#}"), None),
                }
            }
            "publish" => {
                let Some(handoff) = payload.get("handoff").and_then(Value::as_str) else {
                    return response_failure(
                        None,
                        COMMAND,
                        "publish requires a handoff token",
                        None,
                    );
                };
                let Some(event) = payload.get("event").cloned() else {
                    return response_failure(None, COMMAND, "publish requires an event", None);
                };
                let receipt = engine.plugin_event_publish(handoff, event).await;
                response_success(
                    None,
                    COMMAND,
                    Some(serde_json::to_value(receipt).unwrap_or(Value::Null)),
                )
            }
            "revoke" => {
                let Some(plugin) = payload.get("plugin").and_then(Value::as_str) else {
                    return response_failure(None, COMMAND, "revoke requires plugin", None);
                };
                let source = payload.get("source").and_then(Value::as_str);
                match engine.plugin_event_revoke(plugin, source).await {
                    Ok(()) => {
                        response_success(None, COMMAND, Some(serde_json::json!({"revoked": true})))
                    }
                    Err(error) => response_failure(None, COMMAND, &format!("{error:#}"), None),
                }
            }
            other => response_failure(
                None,
                COMMAND,
                &format!("unknown plugin_events op: {other}"),
                None,
            ),
        }
    }
}
