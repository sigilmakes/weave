//! Anthropic Messages conversion: content blocks, messages, and tools.

use serde_json::{json, Map, Value};

use crate::providers::anthropic::{to_claude_code_name, CacheControl};
use crate::types::{
    AssistantContent, Context, Message, Model, StopReason, Tool, UserMessageContent,
    UserOrToolContent,
};
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

pub(crate) fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

pub(crate) fn convert_content_blocks(content: &[UserOrToolContent]) -> Value {
    let has_images = content
        .iter()
        .any(|block| matches!(block, UserOrToolContent::Image(_)));
    if !has_images {
        let text = content
            .iter()
            .map(|block| match crate::types::user_block_payload(block) {
                crate::types::UserBlockPayload::Text(text) => text.to_string(),
                crate::types::UserBlockPayload::Image { data, .. } => data.to_string(),
                crate::types::UserBlockPayload::Audio { .. } => {
                    "[audio omitted: anthropic-messages cannot carry audio input]".to_string()
                }
                crate::types::UserBlockPayload::Opaque(json) => json,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return json!(sanitize_surrogates(&text));
    }
    let mut blocks: Vec<Value> = content
        .iter()
        .map(|block| match crate::types::user_block_payload(block) {
            crate::types::UserBlockPayload::Text(text) => json!({
                "type": "text",
                "text": sanitize_surrogates(text),
            }),
            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime_type,
                    "data": data,
                },
            }),
            crate::types::UserBlockPayload::Audio { .. } => json!({
                "type": "text",
                "text": "[audio omitted: anthropic-messages cannot carry audio input]",
            }),
            crate::types::UserBlockPayload::Opaque(json) => json!({
                "type": "text",
                "text": sanitize_surrogates(&json),
            }),
        })
        .collect();
    let has_text = blocks
        .iter()
        .any(|block| block.get("type").and_then(|value| value.as_str()) == Some("text"));
    if !has_text {
        blocks.insert(0, json!({ "type": "text", "text": "(see attached image)" }));
    }
    json!(blocks)
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
pub fn convert_messages(
    context: &Context,
    model: &Model,
    is_oauth_token: bool,
    cache_control: Option<&CacheControl>,
) -> Vec<Value> {
    let mut params: Vec<Value> = Vec::new();
    let transformed = crate::providers::transform_messages::transform_messages_with_normalizer(
        &context.messages,
        model,
        &|id, _model, _source| Some(normalize_tool_call_id(id)),
    );

    let mut index = 0usize;
    while index < transformed.len() {
        let msg = &transformed[index];
        match msg {
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => {
                    if !text.trim().is_empty() {
                        params.push(json!({
                            "role": "user",
                            "content": sanitize_surrogates(text),
                        }));
                    }
                }
                UserMessageContent::Blocks(blocks) => {
                    let converted: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(text),
                            }),
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": mime_type,
                                    "data": data,
                                },
                            }),
                            crate::types::UserBlockPayload::Audio { .. } => json!({
                                "type": "text",
                                "text": "[audio omitted: anthropic-messages cannot carry audio input]",
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => json!({
                                "type": "text",
                                "text": sanitize_surrogates(&json),
                            }),
                        })
                        .collect();
                    let filtered: Vec<Value> = converted
                        .into_iter()
                        .filter(|block| {
                            if block.get("type").and_then(|value| value.as_str()) == Some("text") {
                                block["text"]
                                    .as_str()
                                    .is_some_and(|text| !text.trim().is_empty())
                            } else {
                                true
                            }
                        })
                        .collect();
                    if filtered.is_empty() {
                        index += 1;
                        continue;
                    }
                    params.push(json!({
                        "role": "user",
                        "content": filtered,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let mut blocks: Vec<Value> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if text.text.trim().is_empty() {
                                continue;
                            }
                            blocks.push(json!({
                                "type": "text",
                                "text": sanitize_surrogates(&text.text),
                            }));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if thinking.redacted.unwrap_or(false) {
                                blocks.push(json!({
                                    "type": "redacted_thinking",
                                    "data": thinking.thinking_signature.clone().unwrap_or_default(),
                                }));
                                continue;
                            }
                            if thinking.thinking.trim().is_empty() {
                                continue;
                            }
                            let signature = thinking.thinking_signature.as_deref().unwrap_or("");
                            if signature.trim().is_empty() {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(&thinking.thinking),
                                }));
                            } else {
                                blocks.push(json!({
                                    "type": "thinking",
                                    "thinking": sanitize_surrogates(&thinking.thinking),
                                    "signature": signature,
                                }));
                            }
                        }
                        AssistantContent::ToolCall(tool_call) => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tool_call.id,
                                "name": if is_oauth_token {
                                    to_claude_code_name(&tool_call.name)
                                } else {
                                    tool_call.name.clone()
                                },
                                "input": Value::Object(tool_call.arguments.clone()),
                            }));
                        }
                    }
                }
                if blocks.is_empty() {
                    index += 1;
                    continue;
                }
                params.push(json!({
                    "role": "assistant",
                    "content": blocks,
                }));
            }
            Message::ToolResult(_tool_result) => {
                // Collect all consecutive toolResult messages into one user turn.
                let mut tool_results: Vec<Value> = Vec::new();
                let mut j = index;
                while j < transformed.len() {
                    let Message::ToolResult(result) = &transformed[j] else {
                        break;
                    };
                    tool_results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": result.tool_call_id,
                        "content": convert_content_blocks(&result.content),
                        "is_error": result.is_error,
                    }));
                    j += 1;
                }
                index = j;
                params.push(json!({
                    "role": "user",
                    "content": tool_results,
                }));
                continue;
            }
        }
        index += 1;
    }

    // Add cache_control to the last user message to cache conversation history.
    if let Some(cache_control) = cache_control {
        if let Some(last) = params.last_mut() {
            if last.get("role").and_then(|value| value.as_str()) == Some("user") {
                let content_value = &mut last["content"];
                if let Value::String(text) = content_value {
                    let text = text.clone();
                    *last = json!({
                        "role": "user",
                        "content": [{
                            "type": "text",
                            "text": text,
                            "cache_control": cache_control.to_json(),
                        }],
                    });
                } else if let Value::Array(blocks) = content_value {
                    if let Some(last_block) = blocks.last_mut() {
                        let block_type = last_block
                            .get("type")
                            .and_then(|value| value.as_str())
                            .unwrap_or("");
                        if block_type == "text"
                            || block_type == "image"
                            || block_type == "tool_result"
                        {
                            last_block
                                .as_object_mut()
                                .expect("content blocks are objects")
                                .insert("cache_control".into(), cache_control.to_json());
                        }
                    }
                }
            }
        }
    }

    params
}

pub fn convert_tools(
    tools: &[Tool],
    is_oauth_token: bool,
    supports_eager_tool_input_streaming: bool,
    cache_control: Option<&CacheControl>,
) -> Vec<Value> {
    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let mut entry = Map::new();
            entry.insert(
                "name".into(),
                json!(if is_oauth_token {
                    to_claude_code_name(&tool.name)
                } else {
                    tool.name.clone()
                }),
            );
            entry.insert("description".into(), json!(tool.description));
            if supports_eager_tool_input_streaming {
                entry.insert("eager_input_streaming".into(), json!(true));
            }
            entry.insert(
                "input_schema".into(),
                json!({
                    "type": "object",
                    "properties": tool.parameters.get("properties").cloned().unwrap_or_else(|| json!({})),
                    "required": tool.parameters.get("required").cloned().unwrap_or_else(|| json!([])),
                }),
            );
            if let Some(cache_control) = cache_control {
                if index == tools.len() - 1 {
                    entry.insert("cache_control".into(), cache_control.to_json());
                }
            }
            Value::Object(entry)
        })
        .collect()
}

pub(crate) fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok(StopReason::Stop),
        "max_tokens" => Ok(StopReason::Length),
        "tool_use" => Ok(StopReason::ToolUse),
        "refusal" | "sensitive" => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AudioContent, ImageContent, ModelInput, TextContent, ToolResultMessage, UserMessage,
        UserMessageContent, UserOrToolContent,
    };

    fn anthropic_model(input: Vec<ModelInput>) -> Model {
        Model {
            id: "claude-sonnet-4-5".into(),
            name: "Claude Sonnet 4.5".into(),
            api: crate::providers::anthropic::API_ANTHROPIC_MESSAGES.into(),
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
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
        anthropic_model(vec![ModelInput::Text, ModelInput::Image])
    }

    fn text_only_model() -> Model {
        anthropic_model(vec![ModelInput::Text])
    }

    fn params(messages: Vec<Message>, model: &Model) -> Vec<Value> {
        convert_messages(
            &Context {
                system_prompt: None,
                messages,
                tools: None,
            },
            model,
            /*is_oauth_token*/ false,
            None,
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
            api: crate::providers::anthropic::API_ANTHROPIC_MESSAGES.into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-4-5".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: crate::types::Usage::default(),
            stop_reason: StopReason::ToolUse,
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
    /// place, and the image rides its own `image` block.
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
                    { "type": "text", "text": "frame one" },
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "QUJD",
                        },
                    },
                    {
                        "type": "text",
                        "text": "[audio omitted: anthropic-messages cannot carry audio input]",
                    },
                    { "type": "text", "text": "frame two" },
                ],
            })]
        );
    }

    /// A tool result has no audio block: its content stays a text string that carries the
    /// omission after the result's own text.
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
                        "type": "tool_use",
                        "id": "toolu_audio",
                        "name": "read_audio",
                        "input": {},
                    }],
                }),
                json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_audio",
                        "content": "transcript\n[audio omitted: anthropic-messages cannot carry \
                                    audio input]",
                        "is_error": false,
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
            params[1]["content"][0]["content"],
            json!("[audio omitted: anthropic-messages cannot carry audio input]")
        );
    }

    /// A tool result image becomes an image block, with a text block ahead of it because the
    /// model needs something to read alongside it.
    #[test]
    fn tool_result_image_is_carried() {
        let params = params(
            vec![read_audio_call(), tool_result(vec![image_block()], false)],
            &vision_model(),
        );
        assert_eq!(
            params[1]["content"][0]["content"],
            json!([
                { "type": "text", "text": "(see attached image)" },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "QUJD",
                    },
                },
            ])
        );
    }

    /// A model without image input never receives the bytes, and the shared transform says so
    /// instead of letting the image vanish.
    #[test]
    fn tool_result_image_is_annotated_for_a_text_only_model() {
        let params = params(
            vec![read_audio_call(), tool_result(vec![image_block()], false)],
            &text_only_model(),
        );
        assert_eq!(
            params[1]["content"][0]["content"],
            json!("(tool image omitted: model does not support images)")
        );
    }

    /// A user turn made only of media has no text of its own; the image block still goes out.
    #[test]
    fn user_turn_of_media_only_keeps_the_image() {
        let params = params(vec![user_blocks(vec![image_block()])], &vision_model());
        assert_eq!(
            params,
            vec![json!({
                "role": "user",
                "content": [{
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "QUJD",
                    },
                }],
            })]
        );
    }
}
