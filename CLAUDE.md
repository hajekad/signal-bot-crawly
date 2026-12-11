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
| `OPENROUTER_API_KEY` / `STT_MODEL` / `TTS_MODEL` / `TTS_VOICE` | No | off / Voxtral / ElevenLabs Flash / `adam` | Speech on OpenRouter (ZDR): voice-message replies and calls |
| `CALLS` | No | on with speech | Answer Signal calls through signal-cli's call tunnel |
| `CLOUDFLARE_ACCOUNT_ID` / `CLOUDFLARE_API_TOKEN` / `SONG_MODELS` | No | off / off / `google/lyria-3-pro` | `generate_song` on Cloudflare's AI API (zero data retention) |
| `MCP_CONFIG` | No | `~/.config/signal-bot-crawly/mcp.json` | Extra MCP servers (standard `mcpServers` JSON) |
| `OPEN_WEBUI_URL` | No | `http://open-webui:8080` | Open WebUI endpoint |
| `OLLAMA_MODEL` | No | `gpt-oss:20b` | Default LLM model |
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
| `signal.rs` | Envelope parsing, mention detection, send/typing/receipt calls, markdown to Signal text styles |
| `webui.rs` | Open WebUI client: LLM chat, web search, image generation, model listing |
| `http.rs` | Hand-written HTTP/1.1 client with chunked transfer encoding, Bearer auth, retry logic |
| `agent.rs` | Tools for the model (web search, art-directed images, Open WebUI skills, MCP tools) and the tool loop |
| `mcp.rs` | MCP client: Streamable HTTP (HTTPS via ureq/rustls) and stdio; parses Open WebUI connections and `mcpServers` JSON |
| `audio.rs` | Audio format sniffing, PCM to WAV, ffmpeg conversion over pipes (voice notes, call audio) |
| `voice.rs` | Speech recognition and synthesis on OpenRouter (ZDR), streamed into calls |
| `call.rs` | Signal calls: tunnel sockets, utterance detection, barge-in, background tools, camera in and out |
| `web.rs` | `read_page` tool: public-only fetch (no loopback/private, per-hop redirect checks), HTML to text with JSON-LD |
| `json.rs` | Key-extractor scanner still used for some Open WebUI responses (everything else uses `serde_json`) |
| `scheduler.rs` | Cron-like scheduling with calendar math (leap years, month lengths, UTC) |
| `crypto.rs` | XChaCha20-Poly1305 sealing with HKDF-SHA256 keys; legacy ChaCha20 reader for migration |
| `store.rs` | Encrypted key-value store and sealed-file helpers |
| `memory.rs` | In-memory conversation sessions (DMs, stay mode) |
| `tavern.rs` | Character cards (V1/V2/V3 PNG), macros, lorebook, SillyTavern-order prompts |
| `cards.rs` | Per-chat encrypted card storage and the picked persona (persists across restarts) |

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
`summarize`, `search <query>`, `imagine <prompt>`, `models`, `use <model>`, `help`, `is this true?` (reply-chain fact-check).

DMs that are not a command trigger an LLM chat response (only from senders in `DM_ALLOW`, which defaults to everyone).

## Docker

```bash
docker compose up -d               # Start everything
```

Signal account linking: `docker compose run --rm signal-cli link -n signal-bot` prints a `sgnl://` URI to scan as a QR code. Do it before the daemon starts; a running daemon holds the account lock.
