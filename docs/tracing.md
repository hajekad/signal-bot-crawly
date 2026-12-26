# Tracing a development conversation

Tracing is off by default. Use a dedicated test instance and invented examples. This is a local JSON Lines diagnostic, not a transcript. It does not enable persistent history or require changes to Open WebUI. It covers the shared chat response path and Telegram transport, not every background task, voice pipeline or provider-internal operation.

## Run

With the normal channel and model environment already configured, use a fresh path outside the repository:

```sh
trace_dir=$(mktemp -d)
export CRAWLY_TRACE_PATH="$trace_dir/turns.jsonl"
# Optional. Use only synthetic, non-sensitive markers.
export CRAWLY_TRACE_PROBES='Pluto,Neptune,March,April,Vietnam,Shortcuts'
printf 'Trace: %s\n' "$CRAWLY_TRACE_PATH"
cargo run --locked
```

The file must not already exist. Creation requests mode `0600`; an invalid path or too many markers prevents startup. Writes stop at 8 MiB or on a write failure, without stopping the bot. Use a fresh path for each run. Unset both variables to disable. Delete files after testing; `forget`, edits and history expiration do **not** remove diagnostic metadata. Don't commit traces or copy them into shared logs.

## Read

```sh
# In another terminal, substitute the printed path for the variable.
tail -f "$CRAWLY_TRACE_PATH"
```

`ms` is elapsed time since trace initialization. `turn` is an opaque run-local key for the chat and message timestamp. An input may be joined to a later target; `context.start.inputs` lists the contributing keys. Follow `parent` and `telegram.sent.message` to check reply mapping. `request` links a single model attempt to its input, HTTP result, response and duration. Fallback attempts and review calls get different numbers. Events outside a scope, including background work, may have null keys. Keys are not Telegram IDs and cannot be joined to an older export.

| Question | Events to inspect |
|---|---|
| Did Telegram deliver it to Crawly? | `telegram.received`, `telegram.denied`, `telegram.duplicate`, `telegram.edit` or `telegram.edit_miss`. Absence alone cannot distinguish upstream filtering from an unsupported event. |
| Was an edit processed? | `inbound.change` and `context.change` identify matches in the incoming batch or existing graph. Check later prompts separately. |
| Was an answer expected? | `inbound.accepted`, `command`, `route` (addressed, stay, pending, observe-only). |
| Was context combined or rewritten? | `context.start`, optional `context.compact`, `context.focus`, `context.ready`, `draft.held`. Compare target, inputs, and revision flags. |
| What reached the model? | `agent.round`, `inference.start`, `inference.request` (ordered row roles, text byte counts, marker slots and tool count), `inference.http`, `inference.response` (marker slots, calls, token usage when available), `inference.end`. A failure before an HTTP response may have only start/request/end. |
| Were tools actually used? | `tool.start` and `tool.end` bracket agent tool dispatch, not registry refresh. `tool.rejected` means the requested tool was not offered. Completion of dispatch does not imply the external action succeeded. |
| Was the draft changed or rejected? | `review.start`, `review.revised`, `validation.empty`, `validation.retry`, `validation.result`. A direct invalid draft gets one tool-free correction. An invalid ambient draft is suppressed. |
| What was sent? | `delivery.plan` precedes final readiness checks. `telegram.send` and `telegram.sent` show each text part and mapped parent. `delivery.result.outcome` is `sent`, `failed`, `partial` (mixed action results), `deferred` (draft still pending), or `suppressed` (no send). For multipart text check `telegram.sent` before `telegram.send_failed`: earlier parts may have arrived even when the overall send failed. `notice.result` covers ordinary command notices. An API acknowledgement is not a read receipt. |

## Check a synthetic edit

Post a deployment in March, edit it to April, then ask for the month. With the example list, `hits: [3]` means **April** (zero-based). Compare the edit, focus, individual request rows, raw response, validation and sent text. A stale word in history alone is not proof of an error. If the correct word never reaches the model, investigate ingestion or prompt construction first. If it reaches the model but the raw answer picks a different month, replay the prompt before blaming delivery. Compare with the visible reply in Telegram.

Matching uses ASCII case-insensitive substrings, not semantics, and only scans text fields. Up to 16 nonempty comma-separated markers, 64 UTF-8 bytes each. The trace stores slot numbers, not marker words. It never writes message bodies, raw prompts, provider errors, tool arguments, authentication headers or actual chat IDs. Timing, lengths and match flags still reveal information, so keep traces private and use synthetic conversations only.

## Check notice relevance

In a fresh test chat request `help`, then ask an unrelated question. With the example probes, `Shortcuts` (slot 5) should appear on the menu’s `telegram.send`, not in the next `inference.request`. Then reply directly to the menu and ask about an option. Its text should now be available. `context.notice.selection` distinguishes `reference` (the preceding notice ID only), `excerpt` (one matching line), `tool` (explicit notice read), and `quote` (native reply ancestry). Ordinary topic searches may also retrieve notices. A `telegram.send` with `notice: true` and `record: true` is indexed as operational evidence, not an assistant example. Existing records without a provenance field remain ordinary messages.
