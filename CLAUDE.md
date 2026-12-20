# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Signal Bot Crawly is a self-hosted Signal messenger bot written in **Rust with a few well-trusted, standard crates** (serde_json, RustCrypto, regex, base64). It bridges Signal group chats with Open WebUI to provide LLM-powered chat summaries, web search, image generation, fact-checking and character personas (Tavern cards). HTTP to the local services and cron scheduling are hand-implemented.

## Build & Run Commands

```bash
# Build
cargo build --release        # Output: target/release/signal-bot-crawly (~3MB)

# Run (requires env vars, see below)
cargo run --release

# Unit tests (no external dependencies)
cargo test --bin signal-bot-crawly

# Integration tests (requires Ollama on localhost:11434)
cargo test --test integration

# Lint
cargo clippy
```

## Required Environment Variables

The main ones; README's Configuration section is the full list, and CI fails when the code reads a variable it doesn't name (`tests/settings_documented.rs`).

| Variable | Required | Default | Purpose |
|----------|----------|---------|---------|
| `SIGNAL_PHONE_NUMBER` | Yes | — | Bot's registered Signal phone number |
| `OPEN_WEBUI_API_KEY` | Yes | — | API key from Open WebUI |
| `SIGNAL_CLI_SOCKET` | No | `$XDG_RUNTIME_DIR/signal-cli/socket` | signal-cli daemon unix socket |
| `SIGNAL_CLI_TCP` | No | | signal-cli daemon `host:port`, overrides the socket |
| `DM_ALLOW` | No | `*` | DM senders (numbers/UUIDs, comma separated) or `*` |
| `SIGNAL_CLI_ATTACHMENTS` | No | `~/.local/share/signal-cli/attachments` | Where received files are deleted |
| `BOT_UUID` | No | asked from signal-cli | Bot account UUID for mention matching |
| `READ_RECEIPTS` | No | `true` | Send read receipts |
| `IMAGE_API_URL` / `IMAGE_API_KEY` | No | Open WebUI's engine | OpenAI-compatible image API for the agent's generate_image |
| `IMAGE_MODEL` / `IMAGE_MODELS` | No | `z-image-turbo` / all | Default image model / allow-list the agent picks from |
| `AUDIO_MODEL` | No | `xiaomi/mimo-v2.6-pro` | Listens to voice messages and music (`none` turns it off) |
| `SPEECH_API_URL` / `SPEECH_API_KEY` / `STT_MODEL` / `TTS_VOICE` | No | off / off / Voxtral / `jessica` | OpenAI-compatible audio API (ZDR): voice-message replies and calls (`OPENROUTER_*` still read) |
| `CALLS` | No | on with speech | Answer Signal calls through signal-cli's call tunnel |
| `LOCAL_UTC_OFFSET` / `LOCAL_EU_DST` | No | `1` / `true` | Local time for planned calls |
| `SONG_API_URL` / `SONG_API_KEY` / `SONG_MODELS` | No | off / off / `google/lyria-3-pro` | `generate_song` model-run endpoint (`CLOUDFLARE_*` still read) |
| `MCP_CONFIG` | No | `~/.config/signal-bot-crawly/mcp.json` | Extra MCP servers (standard `mcpServers` JSON) |
| `OPEN_WEBUI_URL` | No | `http://open-webui:8080` | Open WebUI endpoint |
| `OLLAMA_MODEL` | No | `gurubot/jackrong-qwen3.5-claude-reasoning:latest` | Chat models in priority order, comma separated |
| `BOT_NAME` | No | its Signal profile name | Only when the bot's profile has no name. With a persona, the persona's name comes first |
| `SCHEDULE` | No | `weekly` | Summary frequency: daily/weekly/monthly |
| `SUMMARY_PROMPT` | No | built-in | Custom system prompt for summarization |
| `DM_PROMPT` | No | built-in | Custom system prompt for DM chat responses |
| `SEARCH_PROMPT` | No | built-in | Custom system prompt for search result summarization |
| `FACT_CHECK_PROMPT` | No | built-in | Custom system prompt for fact-checking |

## Architecture

```
Open WebUI (Ollama + SearXNG + ComfyUI)
           │ HTTP + Bearer Auth
    Signal Bot Crawly (Rust binary)
     ├─ Event loop: pushed notifications + 1 s tick
     ├─ Command routing (@bot mentions / DMs)
     ├─ In-memory message accumulation per group
     ├─ Reply chain tracking (~10k msg archive)
     ├─ Per-group model overrides
     └─ Scheduled summarization (09:00 UTC)
           │ unix socket or TCP
    signal-cli daemon (JSON-RPC, manual receive mode)
```

### Module Responsibilities

| File | Purpose |
|------|---------|
| `main.rs` | Event loop, command routing, all handler functions (summarize, search, imagine, fact-check) |
| `rpc.rs` | JSON-RPC 2.0 client for the signal-cli daemon (unix socket or TCP), queues interleaved notifications |
| `config.rs` | Environment variable parsing into `Config` struct |
| `channel.rs` | What every messaging service shares: message types, inbound events, capabilities, and the `Channel` trait; `channel::active()` is the service this process runs on (see `docs/channels.md`) |
| `signal.rs` | Envelope parsing, mention detection, send/typing/receipt calls, markdown to Signal text styles |
| `webui.rs` | Open WebUI client: LLM chat, web search, image generation, model listing |
| `http.rs` | Hand-written HTTP/1.1 client with chunked transfer encoding, Bearer auth, retry logic |
| `agent.rs` | Tools for the model (web search, art-directed images, Open WebUI skills, MCP tools) and the tool loop |
| `mcp.rs` | MCP client: Streamable HTTP (HTTPS via ureq/rustls) and stdio; parses Open WebUI connections and `mcpServers` JSON |
| `audio.rs` | Audio format sniffing, PCM to WAV, ffmpeg conversion over pipes (voice notes, call audio) |
| `voice.rs` | Speech recognition and synthesis on an OpenAI-compatible audio API (ZDR), streamed into calls |
| `call.rs` | Signal calls (1:1 voice/video, group calls, planned calls): tunnel sockets, utterance detection, speech recognition beside the conversation, turn-taking and barge-in with cut-off accounting, background tools, camera in and out |
| `web.rs` | `read_page` tool: public-only fetch (no loopback/private, per-hop redirect checks), HTML to text with JSON-LD |
| `json.rs` | Key-extractor scanner still used for some Open WebUI responses (everything else uses `serde_json`) |
| `scheduler.rs` | Cron-like scheduling with calendar math (leap years, month lengths, UTC); local time (CET with EU summer time) for planned calls |
| `crypto.rs` | XChaCha20-Poly1305 sealing with HKDF-SHA256 keys; legacy ChaCha20 reader for migration |
| `store.rs` | Encrypted key-value store and sealed-file helpers |
| `memory.rs` | In-memory conversation sessions (DMs, stay mode) |
| `tavern.rs` | Character cards (V1/V2/V3 PNG), macros, lorebook, SillyTavern-order prompts |
| `cards.rs` | Per-chat encrypted card storage and the picked persona (persists across restarts) |
| `mimic.rs` | Personas from how someone writes (`MIMIC`): permission rule, graph excerpt, card from the model's reply, card PNG writer for export |

### Architecture direction

Build around standardized protocols, not features: skills, MCP servers, and every channel to
people (a DM, a group, a voice message, a 1:1 call, a group call) are interchangeable ways to
exchange messages with one participant or many. New capabilities should plug in as another
skill, MCP server or channel behind a common interface rather than as special cases in the
event loop. Messaging services sit behind the `Channel` trait in `channel.rs`: use
`channel::active()`, never `signal::` functions, outside `signal.rs`, `call.rs` and Signal's
startup. Calls are still a separate code path (`call.rs`); move toward that shape when
touching them.

### Vendored forks (`vendor/`, git submodules)

- `vendor/signal-cli` (branch `crawly-calls`): group calls (join on ring or group call
  update, relay RingRTC call messages, membership proofs, `startGroupCall` with ring), the
  video media type for 1:1 offers, and received attachments encrypted as they stream in
  (`EphemeralCipher`, key in memory only). Tests: `./gradlew test` (in the GraalVM container
  `container-registry.oracle.com/graalvm/native-image:25` with `--entrypoint bash`); native
  build: `./gradlew nativeCompile`.
- `vendor/signal-call-tunnel` (branch `crawly-video`): pipe audio, video over `<socket>.video`
  (`V`, `F`, `P` participants), relay-only media (`SIGNAL_CALL_TUNNEL_HIDE_IP=1`), group calls
  on the SFU (HTTPS pinned to Signal's root CA). Build/test: `./build.sh` / `./build.sh test` in a
  Debian trixie container; don't set `CARGO_TARGET_DIR` (the nested cubeb build deadlocks).
- Clone with `--recursive`; commit inside the submodule, then the new pointer here.

### Key Design Decisions

- **Dependencies**: only well-trusted, standard crates (serde/serde_json, RustCrypto, regex, base64, ureq + rustls with ring for HTTPS). Don't hand-roll crypto or parsers that a standard crate covers, and don't add crates beyond that kind.
- **Privacy**: every LLM request goes through `webui::completion_body`, which adds `provider.zdr`/`data_collection: deny`. Never log message content, prompts, phone numbers or group names. Delete received attachments after use. Keep conversations in memory only.
- **Blocking I/O**: No async runtime. The socket read timeout (1 s) is the loop tick; each round handles the messages that arrived, then stay mode and schedules. Only `imagine` runs on a worker thread; all threads share the one signal-cli connection in `signal.rs`, which queues notifications that arrive during a call.
- **In-memory state only**: Messages stored in `HashMap<group_id, Vec<Message>>`, archive in `HashMap<timestamp, Message>`. Only settings (models, personas) and uploaded character cards persist, encrypted. Archive caps at ~10k entries (evicts oldest at 12k).
- **Manual receive mode**: the daemon runs with `--receive-mode=manual` and the bot calls `subscribeReceive`, so messages stay on Signal's servers while the bot is down. With on-start mode they would be consumed with nobody listening.
- **Agent configuration lives in Open WebUI**: MCP servers (tool server connections) and skills are read from its API and refreshed every few minutes; the bot runs the tool loop itself because Open WebUI only loops tools for browser sessions. Conversation paths pass the chat id to `agent::complete`; summaries and fact-checks stay tool-free.
- **Release profile optimized for size**: `-Oz`, LTO, single codegen unit, panic=abort, stripped binary.

### Bot Commands

Commands are triggered by `@bot` mentions in groups or plain text in DMs:
`summarize`, `search <query>`, `imagine <prompt>`, `models`, `use <model>`, `voices`, `voice <name>`, `help`, `is this true?` (reply-chain fact-check), `export character <n>`, and with `MIMIC` on `mimic me` / `mimic @someone`.

Calls on request go through the agent's `schedule_call` tool (no command): who ("me", "this group", a member's name), when (`at` local HH:MM or `in_minutes`), and the purpose. Planned calls live in memory only.

DMs that are not a command trigger an LLM chat response (only from senders in `DM_ALLOW`, which defaults to everyone).

## Docker

```bash
docker compose up -d               # Start everything
```

Signal account linking: `docker compose run --rm signal-cli link -n signal-bot` prints a `sgnl://` URI to scan as a QR code. Do it before the daemon starts; a running daemon holds the account lock.
