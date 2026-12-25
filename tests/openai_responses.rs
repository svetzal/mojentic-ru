//! The rules of OPENAI-RESPONSES.md for ordinary requests, asserted on the request
//! that leaves the gateway and on the public result.
#[path = "support/mod.rs"]
pub mod boundary;
#[path = "support/responses.rs"]
pub mod responses;

use mojentic::MojenticError;
use mojentic::llm::gateway::{CompletionConfig, LlmGateway, ReasoningEffort, ResponseFormat};
use mojentic::llm::gateways::{OllamaGateway, OmlxGateway};
use mojentic::llm::recovery::{Category, CompletionDecodeError, Provider, RecoveryCall};
use mojentic::llm::{
    ChatSession, LlmBroker, LlmGatewayResponse, LlmMessage, LlmToolCall, MessageRole, NativeItems,
};
use responses::*;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

type Outcome = Result<LlmGatewayResponse, MojenticError>;

fn hello() -> Vec<LlmMessage> {
    vec![LlmMessage::user("hello")]
}
fn config() -> CompletionConfig {
    CompletionConfig::default()
}
fn preserving() -> CompletionConfig {
    CompletionConfig {
        preserve_reasoning: true,
        ..config()
    }
}
async fn complete(reply: &Value) -> Outcome {
    serve([ok(reply)]).gateway().complete(MODEL, &hello(), None, &config()).await
}
/// The body that the default gateway sends for an ordinary request.
async fn sent(messages: &[LlmMessage], config: &CompletionConfig) -> Value {
    let server = serve([ok(&response("tool_round_3"))]);
    server
        .gateway()
        .complete(MODEL, messages, None, config)
        .await
        .expect("completion");
    server.bodies().remove(0)
}
fn tool_rounds() -> Vec<Reply> {
    (1..=3).map(|round| ok(&response(&format!("tool_round_{round}")))).collect()
}
fn broker(server: &Server) -> LlmBroker {
    LlmBroker::new(MODEL, Arc::new(server.gateway()), None)
}
fn incomplete_reason(error: MojenticError) -> String {
    match error {
        MojenticError::IncompleteCompletion(evidence) => evidence.finish_reason.expect("reason"),
        other => panic!("expected an incomplete completion, got {other:?}"),
    }
}

// Selecting the API

#[tokio::test]
async fn the_default_gateway_sends_to_responses_under_the_configured_base_url() {
    let server = serve([ok(&response("tool_round_3"))]);
    server
        .gateway()
        .complete(MODEL, &hello(), None, &config())
        .await
        .expect("completion");

    assert_eq!(server.paths(), ["/v1/responses"]);
    assert_eq!(
        server.bodies(),
        [json!({"model": MODEL, "input": [user("hello")], "store": false})]
    );
}

#[tokio::test]
async fn chat_completions_when_selected_sends_its_own_body_to_its_own_path() {
    let answer = json!({"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]});
    let server = serve([ok(&answer)]);
    let gateway = server.chat_gateway();
    let result = gateway.complete("gpt-4o", &hello(), None, &config()).await.expect("completion");

    assert_eq!(result.content.as_deref(), Some("hi"));
    assert_eq!(result.native_items, None);
    assert_eq!(server.paths(), ["/v1/chat/completions"]);
    assert_eq!(server.bodies(), [json!({"model": "gpt-4o", "messages": [user("hello")]})]);
}

#[tokio::test]
async fn an_http_failure_is_the_result_and_is_not_sent_to_the_other_api() {
    for status in [400, 404] {
        let body = read("error_orphan_tool_output.json");
        let server = serve([Reply::Body(status, body.into())]);
        let error = server
            .gateway()
            .complete(MODEL, &hello(), None, &config())
            .await
            .expect_err("HTTP");

        assert!(error.to_string().contains(&status.to_string()));
        assert!(error.to_string().contains("validation_error"));
        assert_eq!(server.paths(), ["/v1/responses"]);
    }
}

#[tokio::test]
async fn both_apis_share_embeddings_the_model_list_and_context_windows() {
    let answers = [
        ok(&json!({"data": [{"embedding": [0.5, 0.25]}]})),
        ok(&json!({"data": [{"id": MODEL}]})),
    ];
    let server = serve(answers.clone().into_iter().chain(answers));
    for gateway in [server.gateway(), server.chat_gateway()] {
        let embedding = gateway.calculate_embeddings("hello", None).await.expect("embedding");
        assert_eq!(embedding, [0.5, 0.25]);
        assert_eq!(gateway.get_available_models().await.expect("models"), [MODEL]);
        assert!(gateway.get_model_context_window("gpt-4o").await.expect("window").is_some());
    }
    let paths = ["/v1/embeddings", "/v1/models"];
    assert_eq!(server.paths(), [paths, paths].concat());
}

// Requests

#[tokio::test]
async fn each_control_has_its_own_request_field() {
    let schema = json!({"type": "object"});
    let effort = |effort| CompletionConfig {
        reasoning_effort: Some(effort),
        ..config()
    };
    let format = |format| CompletionConfig {
        response_format: Some(format),
        ..config()
    };
    for (config, expected) in [
        (
            CompletionConfig {
                max_tokens: Some(6000),
                ..config()
            },
            json!({"max_output_tokens": 6000}),
        ),
        (
            CompletionConfig {
                temperature: Some(0.5),
                top_p: Some(0.25),
                ..config()
            },
            json!({"temperature": 0.5, "top_p": 0.25}),
        ),
        (
            CompletionConfig {
                top_k: Some(4),
                num_ctx: Some(100),
                ..config()
            },
            json!({}),
        ),
        (preserving(), json!({})),
        (effort(ReasoningEffort::Disabled), json!({"reasoning": {"effort": "none"}})),
        (effort(ReasoningEffort::Low), json!({"reasoning": {"effort": "low"}})),
        (effort(ReasoningEffort::Medium), json!({"reasoning": {"effort": "medium"}})),
        (effort(ReasoningEffort::High), json!({"reasoning": {"effort": "high"}})),
        (effort(ReasoningEffort::XHigh), json!({"reasoning": {"effort": "xhigh"}})),
        (format(ResponseFormat::Text), json!({"text": {"format": {"type": "text"}}})),
        (
            format(ResponseFormat::JsonObject { schema: None }),
            json!({"text": {"format": {"type": "json_object"}}}),
        ),
        (
            format(ResponseFormat::JsonObject {
                schema: Some(schema.clone()),
            }),
            json!({"text": {"format": {
                "type": "json_schema", "name": "response", "schema": schema, "strict": false,
            }}}),
        ),
    ] {
        let mut body = json!({"model": MODEL, "input": [user("hello")], "store": false});
        for (field, value) in expected.as_object().expect("fields") {
            body[field] = value.clone();
        }
        assert_eq!(sent(&hello(), &config).await, body);
    }
}

#[tokio::test]
async fn an_unknown_model_changes_only_the_model_field() {
    let config = CompletionConfig {
        max_tokens: Some(5),
        temperature: Some(0.5),
        top_p: Some(0.25),
        reasoning_effort: Some(ReasoningEffort::XHigh),
        ..config()
    };
    let mut bodies = Vec::new();
    for model in [MODEL, "gpt-3.5-turbo", "unheard-of"] {
        let server = serve([ok(&response("tool_round_3"))]);
        let tools = LookupBalance::default().tools();
        let result = server.gateway().complete(model, &hello(), Some(&tools), &config).await;
        result.expect("completion");
        let mut body = server.bodies().remove(0);
        assert_eq!(body["model"].take(), model);
        bodies.push(body);
    }
    assert_eq!(bodies[0]["temperature"], 0.5);
    assert_eq!(bodies[0]["tools"], request("tool_round_1")["tools"], "flat, with strict false");
    assert_eq!(bodies[1], bodies[0]);
    assert_eq!(bodies[2], bodies[0]);
}

#[tokio::test]
async fn messages_keep_their_order_and_an_assistant_message_is_text_and_then_its_calls() {
    let call = LlmToolCall {
        id: Some("call_1".into()),
        name: "count".into(),
        arguments: HashMap::from([("n".into(), json!(1))]),
    };
    let calling = |text: Option<&str>| LlmMessage {
        content: text.map(String::from),
        tool_calls: Some(vec![call.clone()]),
        ..LlmMessage::assistant("")
    };
    let result = LlmMessage {
        role: MessageRole::Tool,
        ..calling(Some("2"))
    };
    let messages = [
        LlmMessage::system("Be brief."),
        calling(Some("Counting.")),
        result,
        calling(None),
    ];
    let function_call = json!({
        "type": "function_call", "call_id": "call_1", "name": "count", "arguments": "{\"n\":1}",
    });
    assert_eq!(
        sent(&messages, &config()).await["input"],
        json!([
            {"role": "system", "content": "Be brief."},
            {"role": "assistant", "content": "Counting."},
            function_call,
            {"type": "function_call_output", "call_id": "call_1", "output": "2"},
            function_call,
        ])
    );
}

#[tokio::test]
async fn an_image_file_is_a_data_url_and_an_image_url_is_unchanged() {
    use base64::Engine;
    let captured = request("image")["input"].clone();
    let data_url = captured[0]["content"][1]["image_url"].as_str().expect("data URL");
    let encoded = data_url.strip_prefix("data:image/png;base64,").expect("PNG");
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).expect("base64");
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("pixel.png");
    std::fs::write(&path, bytes).expect("image");

    let text = captured[0]["content"][0]["text"].as_str().expect("text");
    let message = LlmMessage::user(text).with_images(vec![path.display().to_string()]);
    let server = serve([ok(&response("image"))]);
    let result = server.gateway().complete(MODEL, &[message], None, &config()).await;
    assert_eq!(result.expect("completion").content.as_deref(), Some("Red."));
    assert_eq!(server.inputs(), [captured]);

    let url = "https://example.com/pixel.png";
    let message = LlmMessage::user("").with_images(vec![url.into()]);
    let input = sent(&[message], &config()).await["input"].clone();
    assert_eq!(input[0]["content"], json!([{"type": "input_image", "image_url": url}]));
}

// Native items

#[tokio::test]
async fn native_items_replace_content_and_calls_whatever_their_types_and_fields() {
    let items = json!([
        {"type": "hologram", "beam": [1.5, null, {"x": "\u{e9}"}]},
        {"type": "message", "role": "assistant", "phase": "final_answer", "content": []},
    ]);
    let message = assistant("not sent", native(items.clone()));
    assert_eq!(sent(&[message], &config()).await["input"], items);
}

#[tokio::test]
async fn unknown_output_items_come_back_unchanged_in_the_next_request() {
    let mut first = response("tool_round_1");
    let hologram = json!({"type": "hologram", "beam": {"unknown": [1, null]}});
    first["output"].as_array_mut().expect("output").insert(0, hologram);
    let server = serve([ok(&first), ok(&response("tool_round_3"))]);
    let tools = LookupBalance::default().tools();
    broker(&server)
        .generate(&hello(), Some(&tools), None, None)
        .await
        .expect("answer");

    let second = server.inputs().remove(1);
    assert_eq!(
        second.as_array().expect("input")[1..4],
        *first["output"].as_array().expect("items")
    );
}

#[tokio::test]
async fn items_are_sent_after_a_model_change_but_not_to_another_api() {
    let items = response("tool_round_3")["output"].clone();
    let other_model = NativeItems {
        model: "gpt-6.3-astra".into(),
        ..native(items.clone())
    };
    assert_eq!(sent(&[assistant("x", other_model)], &config()).await["input"], items);

    let other_api = NativeItems {
        api: "other".into(),
        ..native(items)
    };
    assert_eq!(
        sent(&[assistant("text", other_api)], &config()).await["input"],
        json!([{"role": "assistant", "content": "text"}])
    );
}

#[tokio::test]
async fn retained_reasoning_without_encrypted_content_fails_before_any_request() {
    for damaged in [None, Some(Value::Null), Some(json!(""))] {
        let mut items = response("tool_round_1")["output"].clone();
        let reasoning = items[0].as_object_mut().expect("reasoning item");
        reasoning.remove("encrypted_content").expect("captured content");
        if let Some(value) = damaged {
            reasoning.insert("encrypted_content".into(), value);
        }
        let server = serve([]);
        let gateway = server.gateway();
        let messages = [assistant("x", native(items))];

        let ordinary = gateway.complete(MODEL, &messages, None, &config()).await.map(drop);
        let object = gateway.complete_json(MODEL, &messages, json!({}), &config()).await.map(drop);
        for result in [ordinary, object] {
            assert!(matches!(result, Err(MojenticError::ConfigError(_))), "{result:?}");
        }
        assert!(gateway.complete_stream_events(MODEL, &messages, &config()).is_err());
        assert!(server.paths().is_empty());
    }
}

#[test]
fn saved_history_restores_native_items_and_older_history_still_loads() {
    let message = assistant("x", native(response("tool_round_1")["output"].clone()));
    let saved = serde_json::to_value(&message).expect("saved");
    let restored: LlmMessage = serde_json::from_value(saved).expect("restored");
    assert_eq!(restored.native_items, message.native_items);

    let saved = serde_json::to_value(LlmMessage::assistant("x")).expect("saved");
    assert!(saved.get("native_items").is_none());
    let restored: LlmMessage = serde_json::from_value(saved).expect("restored");
    assert_eq!(restored.native_items, None);
}

#[tokio::test]
async fn no_other_gateway_sends_native_items() {
    let call = LlmToolCall {
        id: Some("call_1".into()),
        name: "lookup_balance".into(),
        arguments: HashMap::from([("account".into(), json!(1153))]),
    };
    let items = native(response("tool_round_1")["output"].clone());
    let messages = [
        LlmMessage::user("hello"),
        LlmMessage {
            tool_calls: Some(vec![call.clone()]),
            ..assistant("visible", items)
        },
        LlmMessage {
            role: MessageRole::Tool,
            tool_calls: Some(vec![call]),
            ..LlmMessage::assistant("48211")
        },
    ];
    let chat = json!({"choices": [{"message": {"content": "ok"}}]});
    for (provider, answer) in [
        ("openai", &chat),
        ("omlx", &chat),
        ("ollama", &json!({"message": {"content": "ok"}})),
    ] {
        let server = serve([ok(answer)]);
        let transport = boundary::transport_for(&server.url());
        let gateway: Arc<dyn LlmGateway> = match provider {
            "openai" => Arc::new(server.chat_gateway()),
            "omlx" => Arc::new(OmlxGateway::with_host(server.url()).with_transport(transport)),
            _ => Arc::new(OllamaGateway::with_host(server.url()).with_transport(transport)),
        };
        let answer = LlmBroker::new("m", gateway, None).generate(&messages, None, None, None).await;
        assert_eq!(answer.expect("answer"), "ok", "{provider}");

        let raw = server.raw_bodies().remove(0);
        assert!(!raw.contains("native_items") && !raw.contains("encrypted-placeholder"));
        let assistant = &server.bodies()[0]["messages"][1];
        assert_eq!(assistant["content"], "visible");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "lookup_balance");
    }
}

// The tool loop

#[tokio::test]
async fn a_tool_loop_sends_every_captured_item_back_and_runs_each_tool_once() {
    let server = serve(tool_rounds());
    let tool = LookupBalance::default();
    let config = CompletionConfig {
        max_tokens: Some(6000),
        reasoning_effort: Some(ReasoningEffort::High),
        ..config()
    };
    let answer = broker(&server)
        .generate(&[prompt()], Some(&tool.tools()), Some(config), None)
        .await;
    assert!(answer.expect("answer").contains("48,211 cents"));

    for (round, body) in server.bodies().iter().enumerate() {
        let captured = request(&format!("tool_round_{}", round + 1));
        for field in ["model", "input", "tools", "store", "max_output_tokens"] {
            assert_eq!(body[field], captured[field], "{field} in round {}", round + 1);
        }
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }
    assert_eq!(tool.accounts(), [1153, 857]);
}

#[tokio::test]
async fn the_request_comparison_detects_each_item_that_is_lost_moved_or_changed() {
    let server = serve(tool_rounds());
    let tools = LookupBalance::default().tools();
    broker(&server)
        .generate(&[prompt()], Some(&tools), None, None)
        .await
        .expect("answer");
    let inputs = server.inputs();
    let actual = inputs[2].as_array().expect("input");
    let expected = request("tool_round_3")["input"].as_array().expect("captured").clone();
    assert_eq!(*actual, expected);

    let native = expected.iter().enumerate().filter(|(_, item)| item.get("id").is_some());
    let mut checked = 0;
    for (index, item) in native {
        let mut lost = expected.clone();
        lost.remove(index);
        assert_ne!(*actual, lost);
        lost.push(item.clone());
        assert_ne!(*actual, lost, "moved to the end");
        for field in item.as_object().expect("item").keys() {
            let mut changed = expected.clone();
            changed[index][field] = json!("altered");
            assert_ne!(*actual, changed);
        }
        checked += 1;
    }
    assert_eq!(checked, 4, "two rounds of reasoning and a call");
}

#[tokio::test]
async fn an_incomplete_response_that_contains_a_call_runs_no_tool() {
    let server = serve([ok(&constructed_incomplete_tool_call())]);
    let tool = LookupBalance::default();
    let result = broker(&server).generate(&hello(), Some(&tool.tools()), None, None).await;

    assert_eq!(incomplete_reason(result.expect_err("incomplete")), "length");
    assert!(tool.accounts().is_empty());
    assert_eq!(server.paths().len(), 1);
}

// Responses

#[tokio::test]
async fn a_completed_tool_round_has_calls_native_items_usage_and_metadata() {
    let fixture = response("tool_round_1");
    let result = complete(&fixture).await.expect("completion");

    assert_eq!((result.content, result.thinking), (None, None), "reasoning is not thinking");
    assert_eq!(result.tool_calls.len(), 1);
    assert_eq!(result.tool_calls[0].id.as_deref(), fixture["output"][1]["call_id"].as_str());
    assert_eq!(result.tool_calls[0].name, "lookup_balance");
    assert_eq!(result.tool_calls[0].arguments, HashMap::from([("account".into(), json!(1153))]));
    assert_eq!(result.native_items, Some(native(fixture["output"].clone())));
    assert_eq!(result.evidence.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(result.evidence.usage.as_ref(), Some(&fixture["usage"]));
    assert_eq!(result.evidence.provider_model.as_deref(), fixture["model"].as_str());
    assert_eq!(
        result.evidence.metadata,
        HashMap::from([
            ("id".into(), fixture["id"].clone()),
            ("status".into(), json!("completed")),
        ])
    );
}

#[tokio::test]
async fn text_from_every_message_item_is_joined_in_order() {
    let part = |text| json!({"type": "output_text", "text": text});
    let mut fixture = response("tool_round_3");
    fixture["output"] = json!([
        {"type": "message", "content": [part("a"), part("b")]},
        {"type": "reasoning"},
        {"type": "message", "content": [part("c")]},
    ]);
    let result = complete(&fixture).await.expect("completion");
    assert_eq!(result.content.as_deref(), Some("abc"));
    assert_eq!(result.evidence.finish_reason.as_deref(), Some("stop"));
}

#[tokio::test]
async fn a_truncated_response_reports_why_it_stopped() {
    let mut fixture = response("truncated");
    let result = complete(&fixture).await.expect("completion");
    assert_eq!(result.content, None);
    assert!(result.tool_calls.is_empty());
    assert_eq!(result.evidence.finish_reason.as_deref(), Some("length"));
    assert_eq!(result.evidence.usage.as_ref(), Some(&fixture["usage"]));
    assert_eq!(result.evidence.metadata["status"], "incomplete");
    assert_eq!(
        result.evidence.metadata["incomplete_details"],
        json!({"reason": "max_output_tokens"})
    );

    fixture["incomplete_details"] = json!({"reason": "content_filter"});
    let result = complete(&fixture).await.expect("completion");
    assert_eq!(result.evidence.finish_reason.as_deref(), Some("content_filter"));
}

#[tokio::test]
async fn a_refusal_is_a_finish_reason_and_never_a_broker_success() {
    let mut with_call = constructed_refusal();
    let call = response("tool_round_1")["output"][1].clone();
    with_call["output"].as_array_mut().expect("output").push(call);
    for refusal in [constructed_refusal(), with_call] {
        let result = complete(&refusal).await.expect("completion");
        assert_eq!(result.evidence.finish_reason.as_deref(), Some("refusal"));
        assert_eq!(result.evidence.metadata["refusal"], "I cannot help with that.");
        assert!(result.tool_calls.is_empty());

        let server = serve([ok(&refusal), ok(&refusal)]);
        let broker = broker(&server);
        let text = broker.generate(&hello(), None, None, None).await;
        assert_eq!(incomplete_reason(text.expect_err("refusal")), "refusal");
        let object = broker.generate_object::<City>(&hello(), None, None).await;
        assert_eq!(incomplete_reason(object.expect_err("refusal")), "refusal");
    }
}

#[tokio::test]
async fn a_failed_response_is_a_provider_error_with_its_code() {
    let error = complete(&constructed_failure()).await.expect_err("failed");
    assert!(
        matches!(&error, MojenticError::ProviderError(error) if error["code"] == "server_error")
    );
}

#[tokio::test]
async fn a_response_that_cannot_be_trusted_is_invalid() {
    let call = |fields: Value| {
        let mut call =
            json!({"type": "function_call", "call_id": "c", "name": "n", "arguments": "{}"});
        for (field, value) in fields.as_object().expect("fields") {
            call[field] = value.clone();
        }
        json!({"output": [call]})
    };
    for change in [
        json!({"status": "queued"}),
        json!({"status": null}),
        json!({"status": "incomplete", "incomplete_details": null}),
        json!({"output": null}),
        call(json!({"arguments": "{"})),
        call(json!({"arguments": "[1]"})),
        call(json!({"call_id": null})),
        call(json!({"name": null})),
    ] {
        let mut fixture = response("tool_round_3");
        for (field, value) in change.as_object().expect("fields") {
            fixture[field] = value.clone();
        }
        let error = complete(&fixture).await.expect_err("invalid");
        assert!(error.to_string().contains("Invalid OpenAI response"), "{change}: {error}");
    }
    let server = serve([sse("<html>")]);
    let error = server.gateway().complete(MODEL, &hello(), None, &config()).await;
    assert!(error.expect_err("not JSON").to_string().contains("Invalid OpenAI response"));
}

#[tokio::test]
async fn removed_reasoning_is_reported_once_without_a_retry() {
    let fixture = response("reasoning_removed");
    for recovery in [false, true] {
        let server = serve([ok(&fixture)]);
        let gateway: Arc<dyn LlmGateway> = if recovery {
            Arc::new(server.recovering())
        } else {
            Arc::new(server.gateway())
        };
        let (result, log) = with_log(gateway.complete(MODEL, &hello(), None, &config())).await;
        let evidence = result.expect("completion").evidence;
        assert_eq!(evidence.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(evidence.metadata["input_transformations"], fixture["input_transformations"]);
        assert_eq!(log.matches("did not use 1 reasoning item(s)").count(), 1, "{log}");
        assert_eq!(server.paths().len(), 1);
    }
}

// Structured output

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
struct City {
    city: String,
}

#[tokio::test]
async fn structured_output_returns_the_object_and_sends_strict_false() {
    let server = serve([ok(&response("structured"))]);
    let text = request("structured")["text"].clone();
    let schema = text["format"]["schema"].clone();
    let result = server
        .gateway()
        .complete_json_response(MODEL, &hello(), schema, &config())
        .await;
    let result = result.expect("object");
    assert_eq!(result.object.expect("object")["city"], "Ottawa");
    assert_eq!(result.native_items, Some(native(response("structured")["output"].clone())));
    assert_eq!(server.bodies()[0]["text"], text);

    let server = serve([ok(&response("structured"))]);
    let city: City = broker(&server).generate_object(&hello(), None, None).await.expect("city");
    assert_eq!(city.city, "Ottawa");
}

#[tokio::test]
async fn structured_output_reads_only_the_last_message_and_needs_json() {
    let message =
        |text| json!({"type": "message", "content": [{"type": "output_text", "text": text}]});
    let mut fixture = response("structured");
    fixture["output"].as_array_mut().expect("output").insert(0, message("{}"));
    let object = |fixture: Value| async move {
        serve([ok(&fixture)])
            .gateway()
            .complete_json(MODEL, &hello(), json!({}), &config())
            .await
    };
    assert_eq!(object(fixture.clone()).await.expect("object")["city"], "Ottawa");

    for output in [json!([message("no")]), json!([])] {
        fixture["output"] = output;
        assert!(object(fixture.clone()).await.is_err());
    }
}

#[tokio::test]
async fn a_truncated_object_is_an_incomplete_completion_that_is_traced() {
    let (tracer, traces) = tracer();
    let server = serve([ok(&response("truncated"))]);
    let broker = LlmBroker::new(MODEL, Arc::new(server.gateway()), Some(tracer));
    let error = broker
        .generate_object::<City>(&hello(), None, None)
        .await
        .expect_err("truncated");
    assert_eq!(incomplete_reason(error), "length");

    let traces = traces.lock().expect("traces");
    assert_eq!(traces.replies[0].evidence.usage, Some(response("truncated")["usage"].clone()));
}

// Chat sessions

/// The input of a second user turn, after a first turn with two tool rounds.
async fn second_turn(config: CompletionConfig, max_context: usize) -> (String, Vec<Value>) {
    let server = serve(tool_rounds().into_iter().chain([ok(&response("tool_round_3"))]));
    let mut session = ChatSession::builder(broker(&server))
        .tools(LookupBalance::default().tools())
        .completion_config(config)
        .max_context(max_context)
        .build();
    let question = prompt().content.expect("prompt");
    let answer = session.send(&question).await.expect("first turn");
    session.send("Thanks").await.expect("second turn");
    let mut input = server.inputs().pop().expect("last request");
    let input = input.as_array_mut().expect("input");
    assert_eq!(input.remove(0)["role"], "system");
    (answer, input.clone())
}

#[tokio::test]
async fn a_session_keeps_the_whole_turn_only_when_it_preserves_reasoning() {
    let (_, input) = second_turn(preserving(), 100_000).await;
    let mut expected = request("tool_round_3")["input"].as_array().expect("input").clone();
    expected.extend(response("tool_round_3")["output"].as_array().expect("output").clone());
    expected.push(user("Thanks"));
    assert_eq!(input, expected);

    let (answer, input) = second_turn(config(), 100_000).await;
    let question = prompt().content.expect("prompt");
    let assistant = json!({"role": "assistant", "content": answer});
    assert_eq!(input, [user(&question), assistant, user("Thanks")]);
}

#[tokio::test]
async fn trimming_never_leaves_a_tool_result_without_its_call() {
    let ids = |input: &[Value], kind: &str| -> Vec<String> {
        let items = input.iter().filter(|item| item["type"] == kind);
        items.map(|item| item["call_id"].as_str().expect("ID").to_string()).collect()
    };
    let mut lengths = std::collections::BTreeSet::new();
    for max_context in (20..400).step_by(30) {
        let (_, input) = second_turn(preserving(), max_context).await;
        assert_eq!(ids(&input, "function_call_output"), ids(&input, "function_call"));
        lengths.insert(input.len());
    }
    assert!(lengths.len() >= 4, "the limits cut the turn at several places: {lengths:?}");
}

#[tokio::test]
async fn a_session_drops_a_call_that_no_tool_can_answer() {
    let server = serve([ok(&response("tool_round_1")), ok(&response("tool_round_3"))]);
    let mut session = ChatSession::builder(broker(&server)).completion_config(preserving()).build();
    assert_eq!(session.send("hello").await.expect("first turn"), "");
    session.send("Thanks").await.expect("second turn");

    let input = server.inputs().pop().expect("last request");
    let items = input.as_array().expect("input");
    assert!(items.iter().all(|item| item.get("type").is_none()), "{input}");
    assert_eq!(items.last(), Some(&user("Thanks")));
}

// Recovery

#[tokio::test]
async fn a_retry_sends_an_identical_body_with_its_native_items() {
    let server = serve([busy(), ok(&response("tool_round_1"))]);
    let messages = [assistant(
        "x",
        native(response("tool_round_1")["output"].clone()),
    )];
    let result = server
        .recovering()
        .complete_with_recovery(MODEL, &messages, None, &config(), &RecoveryCall::default())
        .await
        .expect("recovered");

    assert_eq!(result.report.identity.wire_attempt, 2);
    assert_eq!(result.report.progress.observed.completed_tool_calls, 1);
    assert_eq!(
        result.value.native_items,
        Some(native(response("tool_round_1")["output"].clone()))
    );
    let bodies = server.raw_bodies();
    assert_eq!(bodies[0], bodies[1]);
    assert!(bodies[0].contains("encrypted-placeholder-01"));
}

#[tokio::test]
async fn recovery_reports_typed_failures_and_does_not_send_them_again() {
    let rejected = read("error_orphan_tool_output.json");
    for (reply, category, code) in [
        (Reply::Body(400, rejected.into()), Category::Http, None),
        (ok(&response("truncated")), Category::Protocol, None),
        (ok(&constructed_failure()), Category::ProviderResponse, Some("server_error")),
        (sse("<html>"), Category::Protocol, None),
    ] {
        let server = serve([reply]);
        let error = server
            .recovering()
            .complete_with_recovery(MODEL, &hello(), None, &config(), &RecoveryCall::default())
            .await
            .err()
            .expect("failure");
        assert_eq!(error.failure.provider, Provider::OpenAi);
        assert_eq!(error.failure.category, category);
        assert_eq!(error.failure.provider_code.as_ref().map(|code| code.as_str()), code);
        assert_eq!(server.paths(), ["/v1/responses"]);
        if category == Category::Protocol && error.failure.http_status == Some(200) {
            let cause = error.failure.inspect_cause().expect("cause");
            let length = cause.downcast_ref::<CompletionDecodeError>();
            assert_eq!(
                length == Some(&CompletionDecodeError::Length),
                !error.failure.inspect_response_bytes().starts_with(b"<")
            );
        }
    }
}

#[tokio::test]
async fn structured_recovery_returns_the_object_and_rejects_a_refusal() {
    let server = serve([
        busy(),
        ok(&response("structured")),
        ok(&constructed_refusal()),
    ]);
    let gateway = server.recovering();
    let object = gateway.complete_json(MODEL, &hello(), json!({}), &config()).await;
    assert_eq!(object.expect("object")["city"], "Ottawa");

    let error = gateway.complete_json(MODEL, &hello(), json!({}), &config()).await;
    let Err(MojenticError::Recovery(error)) = error else {
        panic!("a refusal is not an object")
    };
    let cause = error.failure.inspect_cause().expect("cause").to_string();
    assert!(cause.contains("refusal"), "{cause}");
}

// Private evidence

#[tokio::test]
async fn both_trace_events_name_the_api_and_hold_no_native_items() {
    let chat = json!({"choices": [{"message": {"content": "a"}}]});
    for (api, answer) in [
        ("responses", response("tool_round_1")),
        ("chat_completions", chat),
    ] {
        let server = serve([ok(&answer)]);
        let gateway = if api == "responses" {
            server.gateway()
        } else {
            server.chat_gateway()
        };
        let (tracer, traces) = tracer();
        let broker = LlmBroker::new(MODEL, Arc::new(gateway), Some(tracer));
        let messages = [assistant(
            "x",
            native(response("tool_round_1")["output"].clone()),
        )];
        broker.generate_response(&messages, None, None, None).await.expect("completion");

        let traces = traces.lock().expect("traces");
        let (call, reply) = (&traces.calls[0], &traces.replies[0]);
        assert_eq!(call.metadata["api"], api);
        assert_eq!(reply.evidence.metadata["api"], api);
        for text in [json!(call).to_string(), json!(reply).to_string()] {
            assert!(!text.contains("encrypted"), "{text}");
        }
    }
}

#[tokio::test]
async fn default_formatting_logs_and_errors_omit_native_items() {
    const SENTINEL: &str = "SENTINEL-ENCRYPTED";
    let mut first = response("tool_round_1");
    first["output"][0]["encrypted_content"] = json!(SENTINEL);
    let mut truncated = constructed_incomplete_tool_call();
    truncated["output"] = first["output"].clone();
    let mut untrusted = first.clone();
    untrusted["status"] = json!("queued");
    let rejected = || Reply::Body(400, read("error_orphan_tool_output.json").into());

    for (replies, recovery) in [
        (vec![ok(&first), rejected()], false),
        (vec![ok(&first), rejected()], true),
        (vec![ok(&truncated)], false),
        (vec![ok(&truncated)], true),
        (vec![ok(&untrusted)], false),
        (vec![ok(&untrusted)], true),
    ] {
        let server = serve(replies);
        let gateway: Arc<dyn LlmGateway> = if recovery {
            Arc::new(server.recovering())
        } else {
            Arc::new(server.gateway())
        };
        let broker = LlmBroker::new(MODEL, gateway, None);
        let tools = LookupBalance::default().tools();
        let (result, log) = with_log(broker.generate(&hello(), Some(&tools), None, None)).await;
        let error = result.expect_err("failure");
        for text in [format!("{error}"), format!("{error:?}"), log] {
            assert!(!text.contains(SENTINEL), "{text}");
        }
        if let MojenticError::Recovery(error) = &error {
            assert!(!json!(error).to_string().contains(SENTINEL));
        }
    }

    let items = native(first["output"].clone());
    assert_eq!(format!("{items:?}"), "NativeItems(openai_responses, 2 item(s))");
    let response = LlmGatewayResponse::<()> {
        native_items: Some(items.clone()),
        ..Default::default()
    };
    assert!(!format!("{response:?} {:?}", assistant("x", items)).contains(SENTINEL));
}
