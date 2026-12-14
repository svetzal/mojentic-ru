# OpenAI Responses API fixtures

Requests and raw responses from the live OpenAI Responses API, for the gateway
tests in every port. The contract that uses them is `OPENAI-RESPONSES.md` at
the monorepo root.

Captured on 2026-12-14 from `POST https://api.openai.com/v1/responses` with
`gpt-6.2-sol`. One edit was made: each `encrypted_content` value is replaced
with a short placeholder. The same value has the same placeholder in every
file, so a test can compare a response item with the item in the next request.
Response headers are not included.

| File | What it shows |
| ---- | ------------- |
| `tool_round_1`, `_2`, `_3` | One broker call with two tool rounds. Rounds 1 and 2 return a `reasoning` item and a `function_call`. Each later request contains every earlier output item, unchanged and in order |
| `reasoning_removed` | The round 2 request with the `reasoning` item moved to the end. HTTP 200, with the loss reported in `input_transformations` |
| `error_reasoning_altered` | HTTP 400 for an altered `encrypted_content`. Response only |
| `error_orphan_tool_output` | HTTP 400 for a `function_call_output` with no matching `function_call` |
| `structured` | `text.format` with `strict: false` and an optional property |
| `error_strict_schema` | HTTP 400 for the same schema with `strict: true` |
| `truncated` | `status: "incomplete"`, reason `max_output_tokens`, no message item |
| `image` | `input_image` with a data URL |
| `stream_text.sse` | A text stream. It ends with `response.completed` and has no `[DONE]` marker |
| `stream_tool_call.sse` | Reasoning, a reasoning summary and a tool call. The `encrypted_content` in `response.output_item.added` differs from the complete value in `response.output_item.done` |
| `stream_truncated.sse` | Ends with `response.incomplete`. The server reported zero usage |

Except for `error_reasoning_altered`, each `.request.json` file is the request body that produced the response with
the same name.
