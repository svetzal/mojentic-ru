# OpenAI Gateway

OpenAI has two APIs for completions. `OpenAIConfig.api` selects one for
`OpenAIGateway`.

| `OpenAIApi` | Endpoint | Use it for |
| ----------- | -------- | ---------- |
| `Responses` | `/responses` | OpenAI. This is the default. |
| `ChatCompletions` | `/chat/completions` | Another server that has only Chat Completions. |

OpenAI's newer reasoning models accept function tools only on the Responses API.

## Select the API

```rust,no_run
use mojentic::llm::gateways::{OpenAIApi, OpenAIConfig, OpenAIGateway};
use mojentic::llm::LlmBroker;
use std::sync::Arc;

let openai = LlmBroker::new("gpt-6.2-sol", Arc::new(OpenAIGateway::new()), None);

let compatible = OpenAIGateway::with_config(OpenAIConfig {
    base_url: "http://localhost:8080/v1".into(),
    api: OpenAIApi::ChatCompletions,
    ..Default::default()
});
let compatible = LlmBroker::new("my-model", Arc::new(compatible), None);
```

Set `OpenAIApi::ChatCompletions` when `base_url` or `OPENAI_API_ENDPOINT` points to
an OpenAI-compatible server without `/responses`. The base URL and the model name do
not select the API. A request that fails is never sent to the other API. For oMLX,
use [its own gateway](omlx.md).

Embeddings, the model list and context-window lookup are the same for both.

| Variable | Default | Meaning |
| -------- | ------- | ------- |
| `OPENAI_API_KEY` | none | The API key |
| `OPENAI_API_ENDPOINT` | `https://api.openai.com/v1` | The base URL |

## What each API receives

| Configuration | Responses | Chat Completions |
| ------------- | --------- | ---------------- |
| `max_tokens` | `max_output_tokens`, which includes reasoning tokens | `max_tokens`, or `max_completion_tokens` for a registered reasoning model |
| `temperature` | sent | sent, adapted for a registered model that restricts it |
| `top_p` | sent | sent |
| `reasoning_effort` | `reasoning.effort` | `reasoning_effort` |
| `preserve_reasoning` | accepted | rejected before the request |
| `response_format` | `text.format` | `response_format` |
| `top_k`, `num_ctx` | not sent | not sent |

On Responses, the gateway sends each control for every model and does not use the
[model registry](openai_model_registry.md). A model can reject a control. For
example, `gpt-6.2-sol` rejects `temperature`. The provider's HTTP 400 is then the
error.

On both APIs, `Disabled` sends the effort `none`, and `Low`, `Medium`, `High` and
`XHigh` send their own names. `Enabled` has no OpenAI equivalent and fails before the
request. See [reasoning controls](reasoning_effort.md).

Requests to Responses always set `store: false`. Mojentic sends `strict: false` for
each tool and each response schema, because the API changes or rejects ordinary
schemas when `strict` is absent.

## Reasoning between requests

A Responses answer contains the model's reasoning in encrypted form. The model can
use it in the next request only if that request repeats the answer's items, unchanged
and in order. If an item is missing, the API continues without the reasoning, and
usually does not report it.

Mojentic keeps the items in the `native_items` field of `LlmGatewayResponse` and
`LlmMessage`:

- `LlmBroker` always sends them back inside a tool loop. There is no setting.
- `ChatSession` keeps them across user turns when `preserve_reasoning` is `true`. See
  [Building Chatbots](chat_sessions.md#openai-reasoning-across-turns).
- Every other gateway ignores them, and uses `content` and `tool_calls`.

If you keep the history yourself, copy the field to the assistant message:

```rust,no_run
use mojentic::llm::{LlmBroker, LlmMessage};

# async fn example(broker: LlmBroker, mut messages: Vec<LlmMessage>) -> mojentic::Result<()> {
let response = broker.generate_response(&messages, None, None, None).await?;

let mut assistant = LlmMessage::assistant(response.content.unwrap_or_default());
assistant.tool_calls = Some(response.tool_calls).filter(|calls| !calls.is_empty());
assistant.native_items = response.native_items;
messages.push(assistant);
# Ok(())
# }
```

Native items take the place of `content` and `tool_calls` in the request. **If you
edit an assistant message, set its `native_items` to `None`.** Otherwise the API
receives the original text.

Reasoning is tied to everything before it. If you remove or change an earlier message,
or change the system prompt, the API discards the reasoning that follows. It also
discards reasoning from another model. The answer is still successful. When the API
reports the loss, the response metadata has the reasons under `input_transformations`,
and the gateway logs a warning.

A `reasoning` item that has no `encrypted_content` fails before the request with
`MojenticError::ConfigError`.

The items are private. Their `Debug` output, logs, traces and errors show none of their
content. They are in the JSON when you serialize an `LlmMessage`, because a saved
history needs them. An opt-in wire capture also contains them, because it records
complete requests and responses.

## Finish reasons

The Responses API has no finish reason. The gateway derives one:

| Response | `finish_reason` |
| -------- | --------------- |
| completed | `stop` |
| completed, with a function call | `tool_calls` |
| completed, with a refusal | `refusal`. The text is in the metadata under `refusal` |
| incomplete, output limit reached | `length` |
| incomplete, any other reason | that reason |

A failed response is `MojenticError::ProviderError` and carries the provider's error
object. Tool calls are present only with `tool_calls`, so a truncated call never runs.

`generate`, `generate_object` and `generate_stream` return
`MojenticError::IncompleteCompletion` for a refusal or an incomplete response. The error
carries the finish reason, usage and metadata. `generate_response` returns the response,
and you read `evidence.finish_reason`.

The evidence metadata also holds the response's `id`, `status` and, for an incomplete
response, `incomplete_details`. `usage` is the provider's own object, with
`input_tokens` and `output_tokens`.

## Example

`examples/openai_responses_tools.rs` runs a tool call in two rounds, with an ordinary
call and with a stream. It uses tokens on your account.

```bash
cargo run --example openai_responses_tools -- gpt-6.2-sol
```
