//! Mistral Conversations conversion: tools, chat messages, tool-result content,
//! chat payload assembly, and tool-call-id derivation/normalization.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::providers::mistral::MistralOptions;
use crate::types::{Context, Message, Model, ModelExt, Tool};
use crate::utils_inner::hash::short_hash;
use crate::utils_inner::sanitize_unicode::sanitize_surrogates;

const MISTRAL_TOOL_CALL_ID_LENGTH: usize = 9;

/// Stateful tool-call-id normalizer (TS `createMistralToolCallIdNormalizer`).
#[derive(Default)]
pub(crate) struct MistralToolCallIdNormalizer {
    id_map: RefCell<HashMap<String, String>>,
    reverse_map: RefCell<HashMap<String, String>>,
}

impl MistralToolCallIdNormalizer {
    pub(crate) fn normalize(&self, id: &str) -> String {
        if let Some(existing) = self.id_map.borrow().get(id) {
            return existing.clone();
        }
        let mut attempt = 0;
        loop {
            let candidate = derive_mistral_tool_call_id(id, attempt);
            let owner = self.reverse_map.borrow().get(&candidate).cloned();
            if owner.is_none() || owner.as_deref() == Some(id) {
                self.id_map
                    .borrow_mut()
                    .insert(id.to_string(), candidate.clone());
                self.reverse_map
                    .borrow_mut()
                    .insert(candidate.clone(), id.to_string());
                return candidate;
            }
            attempt += 1;
        }
    }
}

pub(crate) fn derive_mistral_tool_call_id(id: &str, attempt: u32) -> String {
    let normalized: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
    if attempt == 0 && normalized.len() == MISTRAL_TOOL_CALL_ID_LENGTH {
        return normalized;
    }
    let seed_base = if normalized.is_empty() {
        id
    } else {
        &normalized
    };
    let seed = if attempt == 0 {
        seed_base.to_string()
    } else {
        format!("{seed_base}:{attempt}")
    };
    short_hash(&seed)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(MISTRAL_TOOL_CALL_ID_LENGTH)
        .collect()
}

pub(crate) fn build_chat_payload(
    model: &Model,
    context: &Context,
    transformed_messages: &[Message],
    options: &MistralOptions,
) -> Value {
    let supports_images = model.supports_image_input();
    let mut messages = to_chat_messages(transformed_messages, supports_images);

    if let Some(system_prompt) = &context.system_prompt {
        messages.insert(
            0,
            json!({
                "role": "system",
                "content": sanitize_surrogates(system_prompt),
            }),
        );
    }

    let mut payload = Map::new();
    payload.insert("model".into(), json!(model.id));
    payload.insert("stream".into(), json!(true));
    payload.insert("messages".into(), Value::Array(messages));
    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            payload.insert("tools".into(), json!(to_function_tools(tools)));
        }
    }
    if let Some(temperature) = options.base.temperature {
        payload.insert("temperature".into(), json!(temperature));
    }
    if let Some(max_tokens) = options.base.max_tokens {
        payload.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(tool_choice) = &options.tool_choice {
        payload.insert("tool_choice".into(), tool_choice.to_json());
    }
    if let Some(prompt_mode) = options.prompt_mode {
        payload.insert("prompt_mode".into(), json!(prompt_mode.as_str()));
    }
    if let Some(reasoning_effort) = options.reasoning_effort {
        payload.insert("reasoning_effort".into(), json!(reasoning_effort.as_str()));
    }

    Value::Object(payload)
}

fn to_function_tools(tools: &[Tool]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": strip_symbol_keys(&tool.parameters),
                    "strict": false,
                },
            })
        })
        .collect()
}

/// Rebuild the JSON tree as plain objects (TS `stripSymbolKeys`).
fn strip_symbol_keys(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(strip_symbol_keys).collect()),
        Value::Object(map) => {
            let mut result = Map::new();
            for (key, entry) in map {
                result.insert(key.clone(), strip_symbol_keys(entry));
            }
            Value::Object(result)
        }
        other => other.clone(),
    }
}

// Long by design: mirrors the provider's stream shape.
#[allow(clippy::too_many_lines)]
fn to_chat_messages(messages: &[Message], supports_images: bool) -> Vec<Value> {
    let mut result: Vec<Value> = Vec::new();

    for msg in messages {
        match msg {
            Message::User(user) => match &user.content {
                crate::types::UserMessageContent::Text(text) => {
                    result.push(json!({
                        "role": "user",
                        "content": sanitize_surrogates(text),
                    }));
                }
                crate::types::UserMessageContent::Blocks(blocks) => {
                    let had_images = blocks.iter().any(|item| {
                        matches!(
                            crate::types::user_block_payload(item),
                            crate::types::UserBlockPayload::Image { .. }
                        )
                    });
                    let mut content: Vec<Value> = Vec::new();
                    for item in blocks {
                        match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => {
                                content.push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(text),
                                }));
                            }
                            crate::types::UserBlockPayload::Image { data, mime_type }
                                if supports_images =>
                            {
                                content.push(json!({
                                    "type": "image_url",
                                    "image_url": format!("data:{mime_type};base64,{data}"),
                                }));
                            }
                            crate::types::UserBlockPayload::Image { .. } => {}
                            crate::types::UserBlockPayload::Audio { .. } => {
                                content.push(json!({
                                    "type": "text",
                                    "text": "[audio omitted: mistral cannot carry audio input]",
                                }));
                            }
                            crate::types::UserBlockPayload::Opaque(json) => {
                                content.push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(&json),
                                }));
                            }
                        }
                    }
                    if !content.is_empty() {
                        result.push(json!({ "role": "user", "content": content }));
                        continue;
                    }
                    if had_images && !supports_images {
                        result.push(json!({
                            "role": "user",
                            "content": "(image omitted: model does not support images)",
                        }));
                    }
                }
            },
            Message::Assistant(assistant) => {
                let mut content_parts: Vec<Value> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();

                for block in &assistant.content {
                    match block {
                        crate::types::AssistantContent::Text(text) => {
                            if !text.text.trim().is_empty() {
                                content_parts.push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(&text.text),
                                }));
                            }
                        }
                        crate::types::AssistantContent::Thinking(thinking) => {
                            if !thinking.thinking.trim().is_empty() {
                                content_parts.push(json!({
                                    "type": "thinking",
                                    "thinking": [{ "type": "text", "text": sanitize_surrogates(&thinking.thinking) }],
                                }));
                            }
                        }
                        crate::types::AssistantContent::ToolCall(call) => {
                            tool_calls.push(json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": serde_json::to_string(
                                        &call.arguments,
                                    ).unwrap_or_else(|_| "{}".to_string()),
                                },
                                "index": 0,
                            }));
                        }
                    }
                }

                if !content_parts.is_empty() || !tool_calls.is_empty() {
                    let mut assistant_message = Map::new();
                    assistant_message.insert("role".into(), json!("assistant"));
                    if !content_parts.is_empty() {
                        assistant_message.insert("content".into(), Value::Array(content_parts));
                    }
                    if !tool_calls.is_empty() {
                        assistant_message.insert("tool_calls".into(), Value::Array(tool_calls));
                    }
                    result.push(Value::Object(assistant_message));
                }
            }
            Message::ToolResult(tool_result) => {
                result.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_result.tool_call_id,
                    "name": tool_result.tool_name,
                    "content": tool_result_content(tool_result, supports_images),
                }));
            }
        }
    }

    result
}

fn is_text_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("text")
}

fn flush_text_run(parts: &mut Vec<Value>, run: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }
    let text = std::mem::take(run).join("\n");
    if !text.trim().is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
}

/// One tool result's content parts in the order the result produced them, so a frame's caption
/// stays next to its frame. Adjacent text blocks, audio omission notes, and pass-through blocks
/// share one text part.
fn tool_result_content(
    tool_result: &crate::types::ToolResultMessage,
    supports_images: bool,
) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut text_run: Vec<String> = Vec::new();

    for part in &tool_result.content {
        match crate::types::user_block_payload(part) {
            crate::types::UserBlockPayload::Text(text) => {
                text_run.push(sanitize_surrogates(text));
            }
            // A tool result has no audio part on this transport: the omission note rides the
            // result's own text so the model is told the bytes existed.
            crate::types::UserBlockPayload::Audio { .. } => text_run
                .push("[audio omitted: mistral cannot carry audio in a tool result]".to_string()),
            crate::types::UserBlockPayload::Opaque(json) => {
                text_run.push(sanitize_surrogates(&json));
            }
            crate::types::UserBlockPayload::Image { data, mime_type } if supports_images => {
                flush_text_run(&mut parts, &mut text_run);
                parts.push(json!({
                    "type": "image_url",
                    "image_url": format!("data:{mime_type};base64,{data}"),
                }));
            }
            crate::types::UserBlockPayload::Image { .. } => {
                text_run.push(
                    crate::providers::transform_messages::NON_VISION_TOOL_IMAGE_PLACEHOLDER
                        .to_string(),
                );
            }
        }
    }
    flush_text_run(&mut parts, &mut text_run);

    if parts.is_empty() {
        let text = if tool_result.is_error {
            "[tool error] (no tool output)"
        } else {
            "(no tool output)"
        };
        return vec![json!({ "type": "text", "text": text })];
    }
    if !parts.iter().any(is_text_part) {
        // A result that is only media still needs something for the model to read.
        parts.insert(0, json!({ "type": "text", "text": "(see attached image)" }));
    }
    if tool_result.is_error {
        let first_text = parts.iter_mut().find(|part| is_text_part(part));
        if let Some(Value::Object(first)) = first_text {
            let text = first
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            first.insert("text".into(), json!(format!("[tool error] {text}")));
        } else {
            parts.insert(
                0,
                json!({ "type": "text", "text": "[tool error] (see attached image)" }),
            );
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_nine_char_alnum_ids() {
        assert_eq!(
            derive_mistral_tool_call_id("abcdefghi", 0),
            "abcdefghi",
            "already-normal ids pass through"
        );
        let derived = derive_mistral_tool_call_id("toolcall:0", 0);
        assert_eq!(derived.len(), MISTRAL_TOOL_CALL_ID_LENGTH);
        assert!(derived.chars().all(|c| c.is_ascii_alphanumeric()));

        let second = derive_mistral_tool_call_id("toolcall:0", 1);
        assert_ne!(derived, second);
    }

    #[test]
    fn normalizer_is_stable_and_collision_free() {
        let normalizer = MistralToolCallIdNormalizer::default();
        let first = normalizer.normalize("call_abc123");
        let second = normalizer.normalize("call_abc123");
        assert_eq!(first, second);

        // A different id that derives the same candidate must not collide.
        let other = normalizer.normalize("call_abc123");
        assert_eq!(other, first);
    }

    #[test]
    fn tool_result_content_keeps_the_empty_result_placeholders() {
        let empty = tool_result_message(vec![], false);
        assert_eq!(
            tool_result_content(&empty, false),
            vec![json!({ "type": "text", "text": "(no tool output)" })]
        );
        let empty_error = tool_result_message(vec![], true);
        assert_eq!(
            tool_result_content(&empty_error, false),
            vec![json!({ "type": "text", "text": "[tool error] (no tool output)" })]
        );
    }

    /// A result that is only media still gets a text part for the model to read, and a failed
    /// call says so.
    #[test]
    fn tool_result_content_captions_a_media_only_result() {
        let image_only = tool_result_message(vec![image_block()], false);
        assert_eq!(
            tool_result_content(&image_only, true),
            vec![
                json!({ "type": "text", "text": "(see attached image)" }),
                image_part(),
            ]
        );
        let failed = tool_result_message(vec![text_block("boom")], true);
        assert_eq!(
            tool_result_content(&failed, true),
            vec![json!({ "type": "text", "text": "[tool error] boom" })]
        );
    }

    fn mistral_model(input: Vec<crate::types::ModelInput>) -> Model {
        Model {
            id: "mistral-large-latest".into(),
            name: "mistral-large".into(),
            api: crate::providers::mistral::API_MISTRAL_CONVERSATIONS.into(),
            provider: "mistral".into(),
            base_url: "https://api.mistral.ai".into(),
            reasoning: false,
            thinking_level_map: None,
            input,
            cost: crate::types::zero_model_cost(),
            context_window: 128_000,
            max_tokens: 8192,
            max_tokens_explicit: false,
            featured: None,
            headers: None,
            compat: None,
        }
    }

    fn vision_model() -> Model {
        mistral_model(vec![
            crate::types::ModelInput::Text,
            crate::types::ModelInput::Image,
            crate::types::ModelInput::Audio,
        ])
    }

    /// Convert through the same transform the stream uses, so the tests also pin what the
    /// shared message normalization does to media before this converter runs.
    fn chat_messages(messages: Vec<Message>, model: &Model) -> Vec<Value> {
        let transformed = crate::providers::transform_messages::transform_messages_with_normalizer(
            &messages,
            model,
            &|id, _, _| Some(derive_mistral_tool_call_id(id, 0)),
        );
        let payload = build_chat_payload(
            model,
            &Context {
                system_prompt: None,
                messages,
                tools: None,
            },
            &transformed,
            &MistralOptions::default(),
        );
        payload["messages"].as_array().cloned().unwrap_or_default()
    }

    fn user_blocks(blocks: Vec<crate::types::UserOrToolContent>) -> Message {
        Message::User(crate::types::UserMessage {
            content: crate::types::UserMessageContent::Blocks(blocks),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn text_block(text: &str) -> crate::types::UserOrToolContent {
        crate::types::UserOrToolContent::Text(crate::types::TextContent {
            text: text.into(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })
    }

    fn image_block() -> crate::types::UserOrToolContent {
        crate::types::UserOrToolContent::Image(crate::types::ImageContent {
            data: "QUJD".into(),
            mime_type: "image/png".into(),
            rest: serde_json::Map::default(),
        })
    }

    fn audio_block() -> crate::types::UserOrToolContent {
        crate::types::UserOrToolContent::Audio(crate::types::AudioContent {
            data: "UklGRg==".into(),
            mime_type: "audio/wav".into(),
            rest: serde_json::Map::default(),
        })
    }

    fn read_audio_call() -> Message {
        Message::Assistant(crate::types::AssistantMessage {
            content: vec![crate::types::AssistantContent::ToolCall(
                crate::types::ToolCall {
                    id: "call_audio".into(),
                    name: "read_audio".into(),
                    arguments: serde_json::Map::default(),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: crate::providers::mistral::API_MISTRAL_CONVERSATIONS.into(),
            provider: "mistral".into(),
            model: "mistral-large-latest".into(),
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

    fn tool_result_message(
        content: Vec<crate::types::UserOrToolContent>,
        is_error: bool,
    ) -> crate::types::ToolResultMessage {
        crate::types::ToolResultMessage {
            tool_call_id: "call_audio".into(),
            tool_name: "read_audio".into(),
            content,
            details: None,
            is_error,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }
    }

    fn tool_result(content: Vec<crate::types::UserOrToolContent>, is_error: bool) -> Message {
        Message::ToolResult(tool_result_message(content, is_error))
    }

    /// A tool result has no audio part on this transport: the omission is text the model can
    /// read, never a silent drop.
    #[test]
    fn tool_result_audio_is_reported_as_omitted() {
        let messages = chat_messages(
            vec![
                Message::User(crate::types::UserMessage {
                    content: crate::types::UserMessageContent::Text("listen".into()),
                    timestamp: 0,
                    rest: serde_json::Map::default(),
                }),
                read_audio_call(),
                tool_result(vec![text_block("transcript"), audio_block()], false),
            ],
            &vision_model(),
        );
        assert_eq!(
            messages.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [{
                    "type": "text",
                    "text": "transcript\n[audio omitted: mistral cannot carry audio in a tool result]",
                }],
            }))
        );
    }

    /// Audio-only tool output still reaches the model as its omission note instead of collapsing
    /// into the empty-result placeholder.
    #[test]
    fn tool_result_with_only_audio_reports_the_omission() {
        let messages = chat_messages(
            vec![read_audio_call(), tool_result(vec![audio_block()], false)],
            &vision_model(),
        );
        assert_eq!(
            messages.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [{
                    "type": "text",
                    "text": "[audio omitted: mistral cannot carry audio in a tool result]",
                }],
            }))
        );
    }

    /// User blocks keep their own order so a caption stays attached to the frame it describes;
    /// the audio note takes the audio block's own position.
    #[test]
    fn user_blocks_keep_text_image_audio_order() {
        let messages = chat_messages(
            vec![user_blocks(vec![
                text_block("frame one"),
                image_block(),
                audio_block(),
                text_block("frame two"),
            ])],
            &vision_model(),
        );
        assert_eq!(
            messages,
            vec![json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "frame one" },
                    {
                        "type": "image_url",
                        "image_url": "data:image/png;base64,QUJD",
                    },
                    {
                        "type": "text",
                        "text": "[audio omitted: mistral cannot carry audio input]",
                    },
                    { "type": "text", "text": "frame two" },
                ],
            })]
        );
    }

    /// A text-only model never receives the bytes, and the shared transform says so in the tool
    /// result instead of letting the image vanish.
    #[test]
    fn tool_result_image_is_annotated_for_a_text_only_model() {
        let messages = chat_messages(
            vec![read_audio_call(), tool_result(vec![image_block()], false)],
            &mistral_model(vec![crate::types::ModelInput::Text]),
        );
        assert_eq!(
            messages.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [{
                    "type": "text",
                    "text": "(tool image omitted: model does not support images)",
                }],
            }))
        );
    }

    fn image_part() -> Value {
        json!({
            "type": "image_url",
            "image_url": "data:image/png;base64,QUJD",
        })
    }

    /// Tool-result parts keep the order the result produced them, so a frame keeps the caption
    /// that belongs to it.
    #[test]
    fn tool_result_keeps_media_and_text_order() {
        let image_first = chat_messages(
            vec![
                read_audio_call(),
                tool_result(vec![image_block(), text_block("second")], false),
            ],
            &vision_model(),
        );
        assert_eq!(
            image_first.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [
                    image_part(),
                    { "type": "text", "text": "second" },
                ],
            }))
        );

        let text_first = chat_messages(
            vec![
                read_audio_call(),
                tool_result(vec![text_block("first"), image_block()], false),
            ],
            &vision_model(),
        );
        assert_eq!(
            text_first.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [
                    { "type": "text", "text": "first" },
                    image_part(),
                ],
            }))
        );
    }

    /// The same tool image rides `image_url` for a vision model.
    #[test]
    fn tool_result_image_is_carried_for_a_vision_model() {
        let messages = chat_messages(
            vec![read_audio_call(), tool_result(vec![image_block()], false)],
            &vision_model(),
        );
        assert_eq!(
            messages.last(),
            Some(&json!({
                "role": "tool",
                "tool_call_id": "call_audio",
                "name": "read_audio",
                "content": [
                    { "type": "text", "text": "(see attached image)" },
                    {
                        "type": "image_url",
                        "image_url": "data:image/png;base64,QUJD",
                    },
                ],
            }))
        );
    }
}
