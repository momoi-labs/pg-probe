---
"pg-probe": minor
---

`pg-probe` now supports structured logging via `--log-format <json|pretty>` (or
`PG_PROBE_LOG_FORMAT`) and `RUST_LOG` filtering, with all logs written to
`stderr`. `pg-probe analyze` and `pg-probe mcp` default to flat
OpenTelemetry-aligned NDJSON, and `pg-probe analyze` logs completed HTTP
requests while propagating W3C `traceparent` and `x-request-id` headers.
`pg-probe capture` keeps its default progress view when `--log-format` is
omitted and emits flat NDJSON when `--log-format=json` or
`PG_PROBE_LOG_FORMAT=json` is set.
