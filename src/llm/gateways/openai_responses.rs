//! The OpenAI Responses API's wire format, without I/O: request bodies from
//! messages and configuration, and gateway responses from response objects.

use super::openai::{openai_effort, present, validate_openai_reasoning};
use super::openai_messages_adapter::encode_images;
use crate::error::{MojenticError, Result};
use crate::llm::gateway::{CompletionConfig, ResponseFormat};
use crate::llm::models::{
    LlmGatewayResponse, LlmMessage, LlmToolCall, MessageRole, NativeItems, ResponseEvidence,
};
use crate::llm::recovery::SemanticProgress;
use crate::llm::tools::LlmTool;
use serde_json::{Value, json};
use std::collections::HashMap;
use tracing::warn;

const API: &str = "openai_responses";
const METADATA_FIELDS: [&str; 4] = [
    "id",
    "status",
    "incomplete_details",
    "input_transformations",
];

/// Why a response object is not a usable response.
pub(crate) enum ResponseError {
    /// The provider's own `error` object.
    Provider(Value),
    Invalid(&'static str),
}

impl From<ResponseError> for MojenticError {
    fn from(error: ResponseError) -> Self {
        match error {
            ResponseError::Provider(error) => MojenticError::ProviderError(error),
            ResponseError::Invalid(reason) => {
                MojenticError::GatewayError(format!("Invalid OpenAI response: {reason}"))
            }
        }
    }
}

/// Build a request body, after the checks that must fail before a request is sent.
pub(crate) fn request_body(
    model: &str,
    messages: &[LlmMessage],
    tools: Option<&[Box<dyn LlmTool>]>,
    config: &CompletionConfig,
) -> Result<Value> {
    validate_openai_reasoning(messages, config)?;
    let mut input = Vec::new();
    for message in messages {
        append_input(&mut input, message)?;
    }

    let mut body = json!({"model": model, "input": input, "store": false});
    if let Some(limit) = config.max_tokens {
        body["max_output_tokens"] = json!(limit);
    }
    if let Some(temperature) = config.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(top_p) = config.top_p {
        body["top_p"] = json!(top_p);
    }
    if let Some(effort) = config.reasoning_effort {
        body["reasoning"] = json!({"effort": openai_effort(effort)});
    }
    if let Some(format) = &config.response_format {
        body["text"] = json!({"format": text_format(format)});
    }
    if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
        body["tools"] = tools.iter().map(|tool| tool_definition(tool.as_ref())).collect();
    }
    Ok(body)
}

/// Without `strict`, the API treats the schema as strict and rejects ordinary ones.
fn text_format(format: &ResponseFormat) -> Value {
    match format {
        ResponseFormat::Text => json!({"type": "text"}),
        ResponseFormat::JsonObject { schema: None } => json!({"type": "json_object"}),
        ResponseFormat::JsonObject {
            schema: Some(schema),
        } => json!({"type": "json_schema", "name": "response", "schema": schema, "strict": false}),
    }
}

/// Without `strict`, the API changes the schema: it makes optional parameters required.
fn tool_definition(tool: &dyn LlmTool) -> Value {
    let function = tool.descriptor().function;
    json!({
        "type": "function",
        "name": function.name,
        "description": function.description,
        "parameters": function.parameters,
        "strict": false,
    })
}

fn append_input(input: &mut Vec<Value>, message: &LlmMessage) -> Result<()> {
    let text = message.content.as_deref().unwrap_or_default();
    match message.role {
        MessageRole::System => input.push(json!({"role": "system", "content": text})),
        MessageRole::User => input.push(json!({"role": "user", "content": user_content(message)})),
        MessageRole::Assistant => match &message.native_items {
            Some(native) if native.api == API => {
                check_retained_reasoning(&native.items)?;
                input.extend(native.items.iter().cloned());
            }
            _ => {
                if !text.is_empty() {
                    input.push(json!({"role": "assistant", "content": text}));
                }
                for call in message.tool_calls.iter().flatten() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id.as_deref().unwrap_or_default(),
                        "name": call.name,
                        "arguments": json!(call.arguments).to_string(),
                    }));
                }
            }
        },
        MessageRole::Tool => {
            let call = message.tool_calls.iter().flatten().next();
            input.push(json!({
                "type": "function_call_output",
                "call_id": call.and_then(|call| call.id.as_deref()).unwrap_or_default(),
                "output": text,
            }));
        }
    }
    Ok(())
}

fn user_content(message: &LlmMessage) -> Value {
    let text = message.content.as_deref().unwrap_or_default();
    let Some(paths) = message.image_paths.as_ref().filter(|paths| !paths.is_empty()) else {
        return json!(text);
    };
    let text = (!text.is_empty()).then(|| json!({"type": "input_text", "text": text}));
    let images = encode_images(paths)
        .into_iter()
        .map(|url| json!({"type": "input_image", "image_url": url}));
    text.into_iter().chain(images).collect()
}

/// The API ignores such an item without a report, so the loss would be silent.
fn check_retained_reasoning(items: &[Value]) -> Result<()> {
    let sealed = |item: &Value| item["encrypted_content"].as_str().is_some_and(|s| !s.is_empty());
    if items.iter().any(|item| item["type"] == "reasoning" && !sealed(item)) {
        return Err(MojenticError::ConfigError(
            "a retained OpenAI reasoning item has no encrypted_content".into(),
        ));
    }
    Ok(())
}

/// Convert a response object. Tool calls are returned only with the finish reason
/// `tool_calls`, so a caller cannot run one from an unfinished response.
pub(crate) fn parse<T: Default>(
    mut response: Value,
    model: &str,
) -> std::result::Result<LlmGatewayResponse<T>, ResponseError> {
    if response["status"] == "failed" {
        return Err(ResponseError::Provider(response["error"].take()));
    }
    let Value::Array(items) = response["output"].take() else {
        return Err(ResponseError::Invalid("missing output"));
    };
    let finish_reason = finish_reason(&response, &items)?;
    let tool_calls = if finish_reason == "tool_calls" {
        function_calls(&items)
            .map(|item| {
                tool_call(item).ok_or(ResponseError::Invalid("function call cannot be read"))
            })
            .collect::<std::result::Result<_, _>>()?
    } else {
        vec![]
    };

    let mut metadata: HashMap<String, Value> = METADATA_FIELDS
        .iter()
        .filter_map(|field| present(&response[*field]).map(|value| (field.to_string(), value)))
        .filter(|(_, value)| value.as_array().is_none_or(|list| !list.is_empty()))
        .collect();
    if finish_reason == "refusal" {
        metadata.insert("refusal".into(), json!(refusals(&items).collect::<String>()));
    }
    if let Some(removed) = metadata.get("input_transformations").and_then(Value::as_array) {
        warn!(
            "OpenAI did not use {} reasoning item(s) from this request. \
             The response metadata gives the reasons under input_transformations.",
            removed.len()
        );
    }

    Ok(LlmGatewayResponse {
        content: content(messages(&items)),
        tool_calls,
        evidence: ResponseEvidence {
            usage: present(&response["usage"]),
            provider_model: response["model"].as_str().map(String::from),
            finish_reason: Some(finish_reason),
            metadata,
        },
        native_items: Some(NativeItems {
            api: API.into(),
            model: model.into(),
            items,
        }),
        ..Default::default()
    })
}

/// Decode the last message of a finished response as JSON.
pub(crate) fn decode_object(
    mut response: LlmGatewayResponse<Value>,
) -> Result<LlmGatewayResponse<Value>> {
    if response.evidence.finish_reason.as_deref() != Some("stop") {
        return Err(MojenticError::IncompleteCompletion(Box::new(response.evidence)));
    }
    let mut items = response.native_items.iter().flat_map(|native| &native.items);
    let last = items.rfind(|item| item["type"] == "message");
    let text = content(last.into_iter())
        .ok_or_else(|| MojenticError::GatewayError("No content in response".to_string()))?;
    response.object = Some(serde_json::from_str(&text)?);
    Ok(response)
}

/// Count the semantic output in a received response object, for recovery progress.
pub(crate) fn observe(response: &Value, progress: &mut SemanticProgress) {
    let items = response["output"].as_array().map_or(&[][..], Vec::as_slice);
    progress.content_bytes = content(messages(items)).map_or(0, |text| text.len() as u64);
    progress.completed_tool_calls = function_calls(items).filter_map(tool_call).count() as u64;
}

fn finish_reason(response: &Value, items: &[Value]) -> std::result::Result<String, ResponseError> {
    let reason = match response["status"].as_str() {
        Some("completed") if refusals(items).next().is_some() => "refusal",
        Some("completed") if function_calls(items).next().is_some() => "tool_calls",
        Some("completed") => "stop",
        Some("incomplete") => match response["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => "length",
            Some(reason) => reason,
            None => return Err(ResponseError::Invalid("incomplete without a reason")),
        },
        _ => return Err(ResponseError::Invalid("unknown status")),
    };
    Ok(reason.into())
}

/// The complete tool call that a `function_call` item holds.
fn tool_call(item: &Value) -> Option<LlmToolCall> {
    Some(LlmToolCall {
        id: Some(item["call_id"].as_str()?.into()),
        name: item["name"].as_str()?.into(),
        arguments: serde_json::from_str(item["arguments"].as_str()?).ok()?,
    })
}

fn function_calls(items: &[Value]) -> impl Iterator<Item = &Value> {
    items.iter().filter(|item| item["type"] == "function_call")
}

fn messages(items: &[Value]) -> impl Iterator<Item = &Value> {
    items.iter().filter(|item| item["type"] == "message")
}

/// The joined text of some message items, or `None` when there is no message.
fn content<'a>(messages: impl Iterator<Item = &'a Value>) -> Option<String> {
    let mut messages = messages.peekable();
    messages.peek()?;
    Some(messages.flat_map(|item| parts(item, "output_text", "text")).collect())
}

fn refusals(items: &[Value]) -> impl Iterator<Item = &str> {
    items.iter().flat_map(|item| parts(item, "refusal", "refusal"))
}

fn parts<'a>(
    item: &'a Value,
    kind: &'static str,
    field: &'static str,
) -> impl Iterator<Item = &'a str> {
    let parts = item["content"].as_array().into_iter().flatten();
    parts
        .filter(move |part| part["type"] == kind)
        .filter_map(move |part| part[field].as_str())
}
