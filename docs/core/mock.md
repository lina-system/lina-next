# Mock gateway (`lina-mock-magpie`)

LINA requires a Magpie model gateway to run. `lina-mock-magpie` (`crates/lina-mock-magpie`) stands in for the Magpie gateway during local development and automated tests by serving scripted OpenAI, Anthropic, and Responses SSE streams at `MAGPIE_BASE_URL` (`--play` reads per-request scripts on loopback).

## Script steps (`script.json`)

| Step | Effect |
| --- | --- |
| `{"say": [...]}` | streams text chunks (`[next]` splits chat bubbles) |
| `{"call": [{"name", "arguments"}]}` | emits `call_<step>_<idx>` tool calls |
| `{"slow": {"chunks", "pause_ms"}}` | pauses between chunks (for steer/stop tests) |
| `{"fail": <status>}` / `{"refuse": {status, body, headers?}}` | HTTP error (`408`/`429`/`5xx` retry up to 3x; `400` fatal) |
| `{"parts": {"parts", "usage?"}}` / `{"hold": [...]}` / `"cut"` | ordered mixed deltas, open hang, or premature EOF |

Embeddings (`/embeddings`) return `404` on CLI; engine tests set `LINA_MOCK_MAGPIE`. A test sets the vectors with `embeddings`, the `usage` a reply carries with `embedding_usage`, and reads every request with `embedding_requests`.

## `scripts/mock-core.sh`

Starts a throwaway PostgreSQL (`pgvector`) instance, runs migrations, and launches `lina-mock-magpie` plus `lina-core serve --engine <lina-engine>` (passing `LINA_CORE_URL` and `LINA_APP_TOKEN` to an optional wrapped command and cleaning up on exit):

```sh
scripts/mock-core.sh -- npm --prefix app run dev
```
