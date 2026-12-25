//! Responses API server-sent events.
//!
//! The stream has no `[DONE]` marker: only a terminal event ends it. Tool calls
//! and native items come from the terminal event's response, because earlier
//! events can hold incomplete items.

use super::openai_responses::{self, ResponseError};
use crate::error::Result;
use crate::llm::gateway::StreamChunk;
use crate::llm::models::{LlmGatewayResponse, ResponseEvidence};
use crate::llm::stream_events::{FrameParser, LineBuffer, StreamEvent, StreamEventError};
use crate::llm::stream_timing::StreamTiming;
use futures::stream::{Stream, StreamExt};
use serde_json::{Value, json};

/// What one line means to every reader of a Responses stream.
pub(crate) enum ResponsesEvent {
    /// Visible text, never empty.
    Text(String),
    /// A non-empty part of a function call's arguments, as the provider sent it.
    Arguments(Value),
    /// One function call item is finished. The call is not executable yet.
    CallDone,
    /// The response finished with `stop` or `tool_calls`.
    Finished(Box<LlmGatewayResponse>),
    /// The response did not finish, or the line is not a valid event.
    Failed(StreamEventError),
}

/// Read one line. Blank lines, comments, event names and unknown events mean nothing.
pub(crate) fn read_line(line: &str, model: &str) -> Option<ResponsesEvent> {
    let data = line.strip_prefix("data:")?;
    let mut event: Value = serde_json::from_str(data).unwrap_or_default();
    let delta = event["delta"].as_str();
    match event["type"].as_str() {
        Some("response.output_text.delta") => match delta {
            Some("") => None,
            Some(text) => Some(ResponsesEvent::Text(text.into())),
            None => Some(invalid("text delta is not a string")),
        },
        Some("response.function_call_arguments.delta") => delta
            .is_some_and(|delta| !delta.is_empty())
            .then(|| ResponsesEvent::Arguments(event)),
        Some("response.output_item.done") if event["item"]["type"] == "function_call" => {
            Some(ResponsesEvent::CallDone)
        }
        Some("response.completed" | "response.incomplete" | "response.failed") => {
            Some(terminal(event["response"].take(), model))
        }
        Some("error") => Some(ResponsesEvent::Failed(StreamEventError::provider_frame(
            json!({"code": event["code"], "message": event["message"], "param": event["param"]}),
        ))),
        Some(_) => None,
        // The text can hold private output, so the error does not repeat it.
        None => Some(invalid("data is not a JSON event")),
    }
}

fn invalid(reason: &str) -> ResponsesEvent {
    ResponsesEvent::Failed(StreamEventError::InvalidStreamEvent(reason.into()))
}

fn terminal(response: Value, model: &str) -> ResponsesEvent {
    match openai_responses::parse(response, model) {
        Ok(parsed) => match parsed.evidence.finish_reason.as_deref() {
            Some("stop" | "tool_calls") => ResponsesEvent::Finished(Box::new(parsed)),
            _ => ResponsesEvent::Failed(StreamEventError::IncompleteCompletion(Box::new(
                parsed.evidence,
            ))),
        },
        Err(ResponseError::Provider(error)) => {
            ResponsesEvent::Failed(StreamEventError::provider_frame(error))
        }
        Err(ResponseError::Invalid(reason)) => invalid(reason),
    }
}

/// The single-turn events API, where a function call is an error.
pub(crate) struct ResponsesEventParser {
    pub(crate) model: String,
}

impl FrameParser for ResponsesEventParser {
    fn parse_line(&mut self, line: &str) -> Vec<StreamEvent> {
        let event = match read_line(line, &self.model) {
            None | Some(ResponsesEvent::Arguments(_)) => return vec![],
            Some(ResponsesEvent::Text(text)) => StreamEvent::Content(text),
            Some(ResponsesEvent::Finished(response)) if response.tool_calls.is_empty() => {
                StreamEvent::Completed(response.evidence)
            }
            Some(ResponsesEvent::Finished(_) | ResponsesEvent::CallDone) => {
                StreamEvent::Error(StreamEventError::UnexpectedToolCalls)
            }
            Some(ResponsesEvent::Failed(error)) => StreamEvent::Error(error),
        };
        vec![event]
    }

    fn partial_evidence(&self) -> Option<ResponseEvidence> {
        None
    }
}

/// The chunks of one line for `complete_stream`.
fn chunks(line: &str, model: &str) -> std::result::Result<Vec<StreamChunk>, StreamEventError> {
    Ok(match read_line(line, model) {
        None | Some(ResponsesEvent::Arguments(_) | ResponsesEvent::CallDone) => vec![],
        Some(ResponsesEvent::Text(text)) => vec![StreamChunk::Content(text)],
        Some(ResponsesEvent::Finished(response)) => {
            let LlmGatewayResponse {
                tool_calls,
                evidence,
                native_items,
                ..
            } = *response;
            let calls = (!tool_calls.is_empty()).then_some(StreamChunk::ToolCalls(tool_calls));
            let completed = native_items.map(|native_items| StreamChunk::Completed {
                evidence,
                native_items,
            });
            calls.into_iter().chain(completed).collect()
        }
        Some(ResponsesEvent::Failed(error)) => return Err(error),
    })
}

/// Read a response body for `complete_stream`, up to its terminal event.
pub(crate) fn responses_body_stream<'a, S, B>(
    bytes: S,
    model: &'a str,
    timing: StreamTiming,
) -> impl Stream<Item = Result<StreamChunk>> + Send + 'a
where
    S: Stream<Item = std::result::Result<B, reqwest::Error>> + Send + 'a,
    B: AsRef<[u8]> + Send + 'a,
{
    async_stream::try_stream! {
        let mut bytes = Box::pin(bytes);
        let mut lines = LineBuffer::default();
        while let Some(chunk) = bytes.next().await {
            for line in lines.push(chunk?.as_ref()) {
                let line = std::str::from_utf8(&line).map_err(|_| {
                    StreamEventError::InvalidStreamEvent("frame is not valid UTF-8".into())
                })?;
                timing.observe_line(line);
                for chunk in chunks(line, model)? {
                    let completed = matches!(chunk, StreamChunk::Completed { .. });
                    yield chunk;
                    if completed {
                        return;
                    }
                }
            }
        }
        Err(StreamEventError::IncompleteStream(None))?;
    }
}
