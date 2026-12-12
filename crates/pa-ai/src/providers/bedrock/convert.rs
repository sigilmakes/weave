//! Bedrock Converse request conversion: messages, system prompt, tool config, and model-capability
//! classification.

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::models::clamp_thinking_level;
use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{
    AssistantContent, CacheRetention, Context, Message, Model, ModelThinkingLevel, Tool,
    UserMessageContent,
};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

fn get_model_match_candidates(model_id: &str, model_name: Option<&str>) -> Vec<String> {
    let mut values = vec![model_id.to_string()];
    if let Some(name) = model_name {
        values.push(name.to_string());
    }
    values
        .iter()
        .flat_map(|value| {
            let lower = value.to_lowercase();
            let dashed = lower.replace(
                |c: char| c.is_whitespace() || c == '_' || c == '.' || c == ':',
                "-",
            );
            [lower, dashed]
        })
        .collect()
}

/// Adaptive thinking support (Opus 4.6+, Sonnet 4.6).
pub fn supports_adaptive_thinking(model_id: &str, model_name: Option<&str>) -> bool {
    get_model_match_candidates(model_id, model_name)
        .iter()
        .any(|s| {
            s.contains("opus-4-6")
                || s.contains("opus-4-7")
                || s.contains("opus-4-8")
                || s.contains("opus-5")
                || s.contains("sonnet-4-6")
                || s.contains("sonnet-5")
                || s.contains("fable-5")
                || s.contains("mythos-5")
                || s.contains("mythos-preview")
        })
}

/// Fable/Mythos models — and Claude Opus 5.5 — think every turn and reject sampling params with a
/// 400.
pub fn supports_always_on_adaptive_thinking(model_id: &str, model_name: Option<&str>) -> bool {
    get_model_match_candidates(model_id, model_name)
        .iter()
        .any(|s| {
            s.contains("fable-5")
                || s.contains("mythos-5")
                || s.contains("mythos-preview")
                || s.contains("opus-5-5")
                || s.contains("opus-5.5")
        })
}

pub fn is_anthropic_claude_model(model: &Model) -> bool {
    let id = model.id.to_lowercase();
    let name = model.name.to_lowercase();
    id.contains("anthropic.claude")
        || id.contains("anthropic/claude")
        || name.contains("anthropic.claude")
        || name.contains("anthropic/claude")
        || name.contains("claude")
}

pub fn supports_prompt_caching(model: &Model) -> bool {
    let candidates = get_model_match_candidates(&model.id, Some(&model.name));
    let has_claude_ref = candidates.iter().any(|s| s.contains("claude"));
    if !has_claude_ref {
        // Application inference profiles don't contain the model name in the ARN. Allow users to
        // force cache points via environment variable.
        return std::env::var("AWS_BEDROCK_FORCE_CACHE").as_deref() == Ok("1");
    }
    candidates.iter().any(|s| {
        s.contains("-4-") || s.contains("claude-3-7-sonnet") || s.contains("claude-3-5-haiku")
    })
}

pub fn supports_thinking_signature(model: &Model) -> bool {
    is_anthropic_claude_model(model)
}

/// Bedrock tool-use IDs are `[a-zA-Z0-9_-]{1,64}`.
pub fn normalize_tool_call_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() > 64 {
        sanitized[..64].to_string()
    } else {
        sanitized
    }
}

/// One Converse content block for an image: the `image` block for a mime type and payload this
/// transport carries, and an explicit text disclosure for anything it cannot, so a stray image
/// degrades to a note instead of taking the worker down.
fn image_content_block(mime_type: &str, data: &str) -> Value {
    let format = match mime_type {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => {
            return json!({
                "text": format!("[image omitted: bedrock does not support {other}]"),
            });
        }
    };
    // The AWS JSON protocol transmits blobs as base64; bad bytes never reach the request.
    if base64::engine::general_purpose::STANDARD
        .decode(data)
        .is_err()
    {
        return json!({
            "text": format!(
                "[image omitted: bedrock cannot decode the base64 {mime_type} image]"
            ),
        });
    }
    json!({
        "image": {
            "format": format,
            "source": { "bytes": data },
        },
    })
}

pub fn build_system_prompt(
    system_prompt: Option<&str>,
    model: &Model,
    cache_retention: CacheRetention,
) -> Option<Vec<Value>> {
    let system_prompt = system_prompt?;
    let mut blocks = vec![json!({ "text": sanitize_surrogates(system_prompt) })];

    if cache_retention != CacheRetention::None && supports_prompt_caching(model) {
        let mut cache_point = Map::new();
        cache_point.insert("type".into(), json!("default"));
        if cache_retention == CacheRetention::Long {
            cache_point.insert("ttl".into(), json!("1h"));
        }
        blocks.push(json!({ "cachePoint": Value::Object(cache_point) }));
    }

    Some(blocks)
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_messages(
    context: &Context,
    model: &Model,
    cache_retention: CacheRetention,
) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();
    let transformed = transform_messages_with_normalizer(&context.messages, model, &|id, _, _| {
        Some(normalize_tool_call_id(id))
    });

    let mut i = 0usize;
    while i < transformed.len() {
        match &transformed[i] {
            Message::User(user) => {
                let content_blocks: Vec<Value> = match &user.content {
                    UserMessageContent::Text(text) => {
                        vec![json!({ "text": sanitize_surrogates(text) })]
                    }
                    UserMessageContent::Blocks(blocks) => blocks
                        .iter()
                        .map(|c| match crate::types::user_block_payload(c) {
                            crate::types::UserBlockPayload::Text(text) => {
                                json!({ "text": sanitize_surrogates(text) })
                            }
                            crate::types::UserBlockPayload::Image { data, mime_type } => {
                                image_content_block(mime_type, data)
                            }
                            crate::types::UserBlockPayload::Audio { .. } => json!({
                                "text": "[audio omitted: bedrock cannot carry audio input]"
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => {
                                json!({ "text": sanitize_surrogates(&json) })
                            }
                        })
                        .collect(),
                };
                result.push(json!({ "role": "user", "content": content_blocks }));
                i += 1;
            }
            Message::Assistant(assistant) => {
                // Bedrock rejects messages with empty content arrays.
                if assistant.content.is_empty() {
                    i += 1;
                    continue;
                }
                let mut content_blocks: Vec<Value> = Vec::new();
                for c in &assistant.content {
                    match c {
                        AssistantContent::Text(text) => {
                            if !text.text.trim().is_empty() {
                                content_blocks
                                    .push(json!({ "text": sanitize_surrogates(&text.text) }));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            content_blocks.push(json!({
                                "toolUse": {
                                    "toolUseId": call.id,
                                    "name": call.name,
                                    "input": call.arguments,
                                }
                            }));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if thinking.thinking.trim().is_empty() {
                                continue;
                            }
                            // Only Anthropic models support the signature field in reasoningText.
                            // For other models we omit it to avoid: "This model doesn't support the
                            // reasoningContent.reasoningText.signature field".
                            if supports_thinking_signature(model) {
                                // Signatures arrive after thinking deltas. If a partial or
                                // externally persisted message lacks a signature, Bedrock rejects
                                // the replayed reasoning block. Fall back to plain text, matching
                                // Anthropic.
                                let signature = thinking
                                    .thinking_signature
                                    .as_deref()
                                    .filter(|signature| !signature.trim().is_empty());
                                match signature {
                                    None => {
                                        content_blocks.push(json!({
                                            "text": sanitize_surrogates(&thinking.thinking)
                                        }));
                                    }
                                    Some(signature) => {
                                        content_blocks.push(json!({
                                            "reasoningContent": {
                                                "reasoningText": {
                                                    "text": sanitize_surrogates(&thinking.thinking),
                                                    "signature": signature,
                                                }
                                            }
                                        }));
                                    }
                                }
                            } else {
                                content_blocks.push(json!({
                                    "reasoningContent": {
                                        "reasoningText": { "text": sanitize_surrogates(&thinking.thinking) }
                                    }
                                }));
                            }
                        }
                    }
                }
                if !content_blocks.is_empty() {
                    result.push(json!({ "role": "assistant", "content": content_blocks }));
                }
                i += 1;
            }
            Message::ToolResult(_) => {
                // Collect all consecutive toolResult messages into a single user message: Bedrock
                // requires all tool results in one message.
                let mut tool_results: Vec<Value> = Vec::new();
                let mut j = i;
                while j < transformed.len() {
                    let Message::ToolResult(current) = &transformed[j] else {
                        break;
                    };
                    tool_results.push(json!({
                        "toolResult": {
                            "toolUseId": current.tool_call_id,
                            "content": current.content.iter().map(|c| match crate::types::user_block_payload(c) {
                                crate::types::UserBlockPayload::Text(text) => {
                                    json!({ "text": sanitize_surrogates(text) })
                                }
                                crate::types::UserBlockPayload::Image { data, mime_type } => {
                                    image_content_block(mime_type, data)
                                }
                                crate::types::UserBlockPayload::Audio { .. } => json!({
                                    "text": "[audio omitted: bedrock cannot carry audio input]"
                                }),
                                crate::types::UserBlockPayload::Opaque(json) => {
                                    json!({ "text": sanitize_surrogates(&json) })
                                }
                            }).collect::<Vec<Value>>(),
                            "status": if current.is_error { "error" } else { "success" },
                        }
                    }));
                    j += 1;
                }
                i = j;
                result.push(json!({ "role": "user", "content": tool_results }));
            }
        }
    }

    // Add a cache point to the last user message for supported Claude models when caching is
    // enabled.
    if cache_retention != CacheRetention::None
        && supports_prompt_caching(model)
        && !result.is_empty()
    {
        let last = result.last_mut().expect("checked non-empty");
        if last.get("role").and_then(Value::as_str) == Some("user") {
            let mut cache_point = Map::new();
            cache_point.insert("type".into(), json!("default"));
            if cache_retention == CacheRetention::Long {
                cache_point.insert("ttl".into(), json!("1h"));
            }
            last.get_mut("content")
                .and_then(Value::as_array_mut)
                .expect("user messages always carry content")
                .push(json!({ "cachePoint": Value::Object(cache_point) }));
        }
    }

    result
}

pub fn convert_tool_config(
    tools: Option<&[Tool]>,
    tool_choice: Option<&BedrockToolChoice>,
) -> Option<Value> {
    let tools = tools?;
    if tools.is_empty() {
        return None;
    }
    if matches!(tool_choice, Some(BedrockToolChoice::None)) {
        return None;
    }

    let bedrock_tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "toolSpec": {
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": { "json": tool.parameters },
                }
            })
        })
        .collect();

    let bedrock_tool_choice = match tool_choice {
        Some(BedrockToolChoice::Auto) => Some(json!({ "auto": {} })),
        Some(BedrockToolChoice::Any) => Some(json!({ "any": {} })),
        Some(BedrockToolChoice::Tool { name }) => Some(json!({ "tool": { "name": name } })),
        _ => None,
    };

    let mut config = Map::new();
    config.insert("tools".into(), Value::Array(bedrock_tools));
    if let Some(choice) = bedrock_tool_choice {
        config.insert("toolChoice".into(), choice);
    }
    Some(Value::Object(config))
}

/// Tool selection.
#[allow(dead_code)] // full TS option surface; variants set by callers
#[derive(Clone, Debug, PartialEq)]
pub enum BedrockToolChoice {
    Auto,
    Any,
    None,
    Tool { name: String },
}

pub fn map_thinking_level_to_effort(model: &Model, level: ModelThinkingLevel) -> &'static str {
    // Clamp to what the model actually supports so callers that bypass clampThinkingLevel can't
    // send an effort the model lacks.
    let effective = clamp_thinking_level(model, level);
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&effective))
        .and_then(std::clone::Clone::clone);
    match mapped.as_deref() {
        Some("low") => return "low",
        Some("medium") => return "medium",
        Some("high") => return "high",
        Some("xhigh") => return "xhigh",
        Some("max") => return "max",
        _ => {}
    }
    match effective {
        ModelThinkingLevel::Minimal | ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High | ModelThinkingLevel::Off => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
    }
}

pub fn map_stop_reason(reason: Option<&str>) -> crate::types::StopReason {
    use crate::types::StopReason;
    match reason {
        Some("end_turn" | "stop_sequence") => StopReason::Stop,
        Some("max_tokens" | "model_context_window_exceeded") => StopReason::Length,
        Some("tool_use") => StopReason::ToolUse,
        _ => StopReason::Error,
    }
}

#[cfg(test)]
mod supports_always_on_adaptive_thinking_tests {
    use super::supports_always_on_adaptive_thinking;

    #[test]
    fn bedrock_always_on_models_reject_sampling_params() {
        assert!(supports_always_on_adaptive_thinking(
            "us.anthropic.claude-opus-5-5-v1",
            Some("Claude Opus 5.5")
        ));
        assert!(supports_always_on_adaptive_thinking(
            "anthropic.claude-fable-5",
            None
        ));
    }

    #[test]
    fn bedrock_optional_thinking_models_keep_sampling_params() {
        assert!(!supports_always_on_adaptive_thinking(
            "us.anthropic.claude-opus-5-v1",
            Some("Claude Opus 5")
        ));
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;
    use crate::types::{
        AudioContent, ImageContent, ModelInput, TextContent, ToolResultMessage, UserMessage,
        UserMessageContent, UserOrToolContent,
    };

    fn bedrock_model(input: Vec<ModelInput>) -> Model {
        Model {
            id: "us.anthropic.claude-sonnet-4-5-20250929-v1:0".into(),
            name: "Claude Sonnet 4.5".into(),
            api: crate::providers::bedrock::API_BEDROCK_CONVERSE_STREAM.into(),
            provider: "amazon-bedrock".into(),
            base_url: "https://bedrock-runtime.us-east-1.amazonaws.com".into(),
            reasoning: false,
            thinking_level_map: None,
            input,
            cost: crate::types::zero_model_cost(),
            context_window: 200_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
        }
    }

    fn vision_model() -> Model {
        bedrock_model(vec![ModelInput::Text, ModelInput::Image])
    }

    fn text_only_model() -> Model {
        bedrock_model(vec![ModelInput::Text])
    }

    fn params(messages: Vec<Message>, model: &Model) -> Vec<Value> {
        convert_messages(
            &Context {
                system_prompt: None,
                messages,
                tools: None,
            },
            model,
            CacheRetention::None,
        )
    }

    fn text_block(text: &str) -> UserOrToolContent {
        UserOrToolContent::Text(TextContent {
            text: text.into(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })
    }

    fn image_block() -> UserOrToolContent {
        UserOrToolContent::Image(ImageContent {
            data: "QUJD".into(),
            mime_type: "image/png".into(),
            rest: serde_json::Map::default(),
        })
    }

    fn audio_block() -> UserOrToolContent {
        UserOrToolContent::Audio(AudioContent {
            data: "UklGRg==".into(),
            mime_type: "audio/wav".into(),
            rest: serde_json::Map::default(),
        })
    }

    fn user_blocks(blocks: Vec<UserOrToolContent>) -> Message {
        Message::User(UserMessage {
            content: UserMessageContent::Blocks(blocks),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn read_audio_call() -> Message {
        Message::Assistant(crate::types::AssistantMessage {
            content: vec![AssistantContent::ToolCall(crate::types::ToolCall {
                id: "toolu_audio".into(),
                name: "read_audio".into(),
                arguments: serde_json::Map::default(),
                thought_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: crate::providers::bedrock::API_BEDROCK_CONVERSE_STREAM.into(),
            provider: "amazon-bedrock".into(),
            model: "us.anthropic.claude-sonnet-4-5-20250929-v1:0".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: crate::types::Usage::default(),
            stop_reason: crate::types::StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn tool_result(content: Vec<UserOrToolContent>, is_error: bool) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: "toolu_audio".into(),
            tool_name: "read_audio".into(),
            content,
            details: None,
            is_error,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    /// User blocks keep their own order: the audio block becomes an explicit omission note in
    /// place, and the image rides the Converse `image` block.
    #[test]
    fn user_blocks_keep_text_image_audio_order() {
        assert_eq!(
            params(
                vec![user_blocks(vec![
                    text_block("frame one"),
                    image_block(),
                    audio_block(),
                    text_block("frame two"),
                ])],
                &vision_model(),
            ),
            vec![json!({
                "role": "user",
                "content": [
                    { "text": "frame one" },
                    {
                        "image": {
                            "format": "png",
                            "source": { "bytes": "QUJD" },
                        },
                    },
                    { "text": "[audio omitted: bedrock cannot carry audio input]" },
                    { "text": "frame two" },
                ],
            })]
        );
    }

    /// A Converse tool result carries text and image blocks only: the audio block is reported
    /// after the result's own text instead of disappearing.
    #[test]
    fn tool_result_audio_is_reported_as_omitted() {
        assert_eq!(
            params(
                vec![
                    read_audio_call(),
                    tool_result(vec![text_block("transcript"), audio_block()], false),
                ],
                &vision_model(),
            ),
            vec![
                json!({
                    "role": "assistant",
                    "content": [{
                        "toolUse": {
                            "toolUseId": "toolu_audio",
                            "name": "read_audio",
                            "input": {},
                        },
                    }],
                }),
                json!({
                    "role": "user",
                    "content": [{
                        "toolResult": {
                            "toolUseId": "toolu_audio",
                            "content": [
                                { "text": "transcript" },
                                { "text": "[audio omitted: bedrock cannot carry audio input]" },
                            ],
                            "status": "success",
                        },
                    }],
                }),
            ]
        );
    }

    /// Audio-only tool output still reaches the model as the omission note.
    #[test]
    fn tool_result_with_only_audio_reports_the_omission() {
        let params = params(
            vec![read_audio_call(), tool_result(vec![audio_block()], false)],
            &vision_model(),
        );
        assert_eq!(
            params[1]["content"][0]["toolResult"]["content"],
            json!([{ "text": "[audio omitted: bedrock cannot carry audio input]" }])
        );
    }

    /// Tool result images are carried as Converse image blocks.
    #[test]
    fn tool_result_image_is_carried() {
        let params = params(
            vec![read_audio_call(), tool_result(vec![image_block()], true)],
            &vision_model(),
        );
        assert_eq!(
            params[1]["content"][0]["toolResult"],
            json!({
                "toolUseId": "toolu_audio",
                "content": [{
                    "image": {
                        "format": "png",
                        "source": { "bytes": "QUJD" },
                    },
                }],
                "status": "error",
            })
        );
    }

    /// A model without image input never receives the bytes, and the shared transform says so
    /// inside the tool result instead of letting the image vanish.
    #[test]
    fn tool_result_image_is_annotated_for_a_text_only_model() {
        let params = params(
            vec![read_audio_call(), tool_result(vec![image_block()], false)],
            &text_only_model(),
        );
        assert_eq!(
            params[1]["content"][0]["toolResult"]["content"],
            json!([{ "text": "(tool image omitted: model does not support images)" }])
        );
    }

    /// An image type Converse has no format for becomes an explicit note: a stray image must not
    /// panic the worker.
    #[test]
    fn unsupported_image_type_becomes_a_text_note() {
        let params = params(
            vec![user_blocks(vec![UserOrToolContent::Image(ImageContent {
                data: "QUJD".into(),
                mime_type: "image/svg+xml".into(),
                rest: serde_json::Map::default(),
            })])],
            &vision_model(),
        );
        assert_eq!(
            params[0]["content"],
            json!([{ "text": "[image omitted: bedrock does not support image/svg+xml]" }])
        );
    }

    /// Bad base64 never reaches the request, and it is reported rather than panicked on.
    #[test]
    fn invalid_base64_image_becomes_a_text_note() {
        let params = params(
            vec![
                read_audio_call(),
                tool_result(
                    vec![UserOrToolContent::Image(ImageContent {
                        data: "not base64!!".into(),
                        mime_type: "image/png".into(),
                        rest: serde_json::Map::default(),
                    })],
                    false,
                ),
            ],
            &vision_model(),
        );
        assert_eq!(
            params[1]["content"][0]["toolResult"]["content"],
            json!([{
                "text": "[image omitted: bedrock cannot decode the base64 image/png image]",
            }])
        );
    }
}
