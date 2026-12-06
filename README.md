<p align="center">
  <h1 align="center">Signal Bot Crawly</h1>
  <p align="center">
    A zero-dependency Rust bot that brings AI capabilities to Signal group chats — powered by Open WebUI.
  </p>
  <p align="center">
    <strong>Chat Summaries</strong> &bull; <strong>Web Search</strong> &bull; <strong>Image Generation</strong> &bull; <strong>Multi-Model Support</strong>
  </p>
</p>

---

## Status

Running in a private group since March 2026. Deployed via the included `Dockerfile`.

## Overview

Signal Bot Crawly is a self-hosted Signal messenger bot written in pure Rust with **zero external crate dependencies**. It acts as middleware between Signal and [Open WebUI](https://github.com/open-webui/open-webui), giving your group chats access to LLM summarization, web search (via SearXNG), and image generation (via ComfyUI) — all running locally on your own hardware.

### Key Features

- **Zero dependencies** — Pure Rust using only `std`. Hand-written HTTP client, JSON parser, base64 encoder, and scheduler.
- **Chat summaries** — On-demand or scheduled (daily/weekly/monthly) summaries of group conversations, attributed by speaker name.
- **Web search** — Query the web through SearXNG with AI-summarized results.
- **Image generation** — Generate images from text prompts via ComfyUI, sent as Signal attachments.
- **Per-group model selection** — Each group can use a different LLM model.
- **Auto-discovery** — Automatically monitors all groups the bot is a member of, with dynamic refresh.
- **Privacy-first** — All data stays on your machine. No cloud APIs, no telemetry.

## Architecture

```
                    ┌─────────────────────────────────────────┐
                    │              Open WebUI                  │
                    │  ┌─────────┐  ┌────────┐  ┌──────────┐ │
                    │  │ Ollama  │  │SearXNG │  │ ComfyUI  │ │
                    │  │  (LLM)  │  │(Search)│  │ (Images) │ │
                    │  └────┬────┘  └───┬────┘  └────┬─────┘ │
                    │       └───────────┴────────────┘        │
                    └──────────────────┬──────────────────────┘
                                       │ HTTP + Bearer Auth
                                       │
┌──────────┐    HTTP     ┌─────────────┴──────────────┐
│  Signal  │◄──────────► │    Signal Bot Crawly        │
│  Users   │             │    (Rust binary, ~3MB)       │
└──────────┘             └─────────────┬──────────────┘
                                       │ HTTP
                           ┌───────────┴───────────┐
                           │ signal-cli daemon      │
                           │ (Signal gateway)       │
                           └───────────────────────┘
```

signal-cli pushes each message to the bot over JSON-RPC (a unix socket, or TCP on the compose network). The bot detects `@mention` commands, routes them through Open WebUI's API over plain HTTP on localhost (no TLS), and sends results back.

## Boundaries and trade-offs

The "zero dependencies" choice is the project's defining property. It also draws a sharp line around what this codebase is and isn't suited for. Read this before deploying somewhere it doesn't fit.

- **HTTP is plaintext-only.** `src/http.rs` speaks HTTP/1.1 over a raw `TcpStream`. There is no TLS, no certificate validation, no proxy support. This is designed for talking to services on `localhost` or a trusted private network (e.g. a Docker network shared with Open WebUI and signal-cli). Do not point it at a public endpoint.
- **Open WebUI responses are read with a key-extractor scanner, not a full parser.** Signal envelopes go through the structured parser in `src/json.rs`; Open WebUI responses still go through the scanner, which walks the byte stream to pull out specific keys without validating structure. It is correct for the well-formed responses Open WebUI emits on a trusted localhost connection. It is not hardened against an adversarial counterparty crafting malicious payloads. If you ever expose the bot to an untrusted server, this is the first thing that would need replacing.
- **At-rest encryption is unauthenticated.** `src/crypto.rs` is ChaCha20 only — no Poly1305, no MAC, no AEAD. The state file (group→model mappings) is encrypted for confidentiality against casual disk access, but a bit-flip in the ciphertext is undetectable and will silently corrupt decrypted output. This is a known limitation, not a bug to fix in a patch release; treat the state file's integrity as a property of filesystem permissions, not of the cipher.
- **One request at a time.** Messages are pushed as they arrive, but commands run in order on the event loop, so a slow LLM call delays the next reply. Only `imagine` runs on a worker thread, one image at a time.
- **Pending messages live in memory.** Messages waiting for the next summary are not written to disk, so a restart drops them.

These are deliberate. Removing any of them would mean adding a dependency, which would defeat the project's defining property. If your deployment can't tolerate one of them, this isn't the right project to fork — pick a bot built on `reqwest` + `serde_json` + `ring` instead.

## What's interesting here

Most of the value of reading this codebase is in the hand-rolled protocol layer. Concrete entry points:

- **`src/http.rs`** (~369 lines): HTTP/1.1 client over `TcpStream`. Handles `Content-Length` and chunked transfer encoding, including the awkward case of a multi-byte UTF-8 codepoint split across a chunk boundary. Bearer auth, basic retry on transient errors. No keep-alive: one request, one connection.
- **`src/json.rs`**: A structured JSON parser (depth-limited, numbers kept as text so millisecond timestamps stay exact) for Signal, and the older key-extractor reader still used for Open WebUI responses. See "Boundaries" above.
- **`src/rpc.rs`**: Newline-delimited JSON-RPC 2.0 client for the signal-cli daemon, over a unix socket or TCP. Queues notifications that arrive while a call waits for its response.
- **`src/crypto.rs`** (~265 lines): ChaCha20 stream cipher per RFC 8439, used for encrypting the at-rest state file. Pure Rust, no `unsafe`. Does not include Poly1305.
- **`src/scheduler.rs`** (~313 lines): Cron-like scheduler with calendar math (UTC, leap years, month lengths). Drives the daily/weekly/monthly summary cadence.
- **`src/base64.rs`** (~49 lines): Base64 encoder for image attachment payloads.

Everything else (`signal.rs`, `webui.rs`, `bot.rs`) is application logic on top of those primitives.

## Commands

Tag the bot using Signal's native @mention in any group chat:

| Command | Description |
|---|---|
| `@bot help` | Show available commands and current model |
| `@bot summarize` | Summarize all messages since the last summary |
| `@bot search <query>` | Search the web and return AI-summarized results |
| `@bot imagine <prompt>` | Generate an image from a text prompt |
| `@bot models` | List available LLM models |
| `@bot use <model>` | Switch the LLM for this group |

Scheduled summaries also run automatically at 09:00 UTC (configurable as daily, weekly, or monthly).

## Prerequisites

You need the following services running **before** starting the bot:

| Service | Purpose | Default URL |
|---|---|---|
| [Open WebUI](https://github.com/open-webui/open-webui) | AI middleware (required) | `http://localhost:3000` |
| [Ollama](https://ollama.ai) | LLM inference (required) | `http://localhost:11434` |
| [SearXNG](https://github.com/searxng/searxng) | Web search (optional) | `http://localhost:8888` |
| [ComfyUI](https://github.com/comfyanonymous/ComfyUI) | Image generation (optional) | `http://localhost:8188` |

### Open WebUI Configuration

Open WebUI must be configured with the following:

1. **API keys enabled** — Set the environment variable `ENABLE_API_KEYS=True` on the Open WebUI container.
2. **Ollama connected** — Set `OLLAMA_BASE_URL` pointing to your Ollama instance.
3. **SearXNG connected** (for search) — Configure the web search integration in Open WebUI admin settings to point to your SearXNG instance (`http://localhost:8888`).
4. **ComfyUI connected** (for images) — Set `COMFYUI_BASE_URL`, `IMAGE_GENERATION_ENGINE=comfyui`, and `ENABLE_IMAGE_GENERATION=true` on the Open WebUI container.

Pull at least one chat model in Ollama:

```bash
ollama pull dolphin-mistral
```

## Setup

### 1. Link a Signal account

You need a dedicated Signal account for the bot (a separate phone number). The bot runs as a linked device of that account through [signal-cli](https://github.com/AsamK/signal-cli) (0.14.x; older releases are unregistered by Signal).

With Docker:

```bash
echo "SIGNAL_PHONE_NUMBER=+1234567890" > .env
docker compose build signal-cli
docker compose run --rm signal-cli link -n signal-bot
```

Without Docker, install signal-cli and run `signal-cli link -n signal-bot`.

Either prints a `sgnl://linkdevice?...` URI. Turn it into a QR code (for example `qrencode -t UTF8 'sgnl://...'`), then on the phone with the bot's Signal account:

1. Open Signal
2. Go to **Settings → Linked Devices**
3. Tap **"+"** (Link New Device)
4. Scan the QR code

Run the link before starting the daemon: a running daemon holds the account lock.

### 2. Generate an Open WebUI API key

1. Open **http://localhost:3000** and log in
2. Click your **profile avatar** (bottom-left)
3. Go to **Settings → Account**
4. Scroll to **API Keys** and click **"+"**
5. Copy the generated key

### 3. Store credentials

```bash
mkdir -p ~/.config/signal-bot-crawly

# Store your Open WebUI API key
echo -n "your-api-key-here" > ~/.config/signal-bot-crawly/api_key
chmod 600 ~/.config/signal-bot-crawly/api_key

# Store your bot's phone number
echo -n "+1234567890" > ~/.config/signal-bot-crawly/phone_number
chmod 600 ~/.config/signal-bot-crawly/phone_number
```

### 4. Start the bot

#### Option A: Run directly

Start the daemon in manual receive mode, so messages wait on Signal's servers while the bot is down:

```bash
signal-cli -a "$(cat ~/.config/signal-bot-crawly/phone_number)" daemon \
    --socket "$XDG_RUNTIME_DIR/signal-cli/socket" --receive-mode=manual --ignore-attachments
```

Then, in another shell:

```bash
export OPEN_WEBUI_URL=http://localhost:3000
export OPEN_WEBUI_API_KEY=$(cat ~/.config/signal-bot-crawly/api_key)
export SIGNAL_PHONE_NUMBER=$(cat ~/.config/signal-bot-crawly/phone_number)
export OLLAMA_MODEL=dolphin-mistral
export SCHEDULE=weekly

cargo run --release
```

The bot finds the socket at `$XDG_RUNTIME_DIR/signal-cli/socket` by default. `cargo run --release -- --once` handles one message and exits, which makes a wrong socket or a dead backend obvious.

`deploy/` holds systemd user units for the same setup: copy `deploy/env.example` to `~/.config/signal-bot-crawly/env`, the binary to `~/.local/bin`, and the two `.service` files to `~/.config/systemd/user/`.

#### Option B: Run with Docker Compose

Put the phone number in `.env` (step 1) and the rest in `docker-compose.yml`:

```yaml
- OPEN_WEBUI_API_KEY=your-api-key-here
- OLLAMA_MODEL=dolphin-mistral
```

Then:

```bash
docker compose up -d
```

### 5. Add the bot to Signal groups

Add the bot's phone number to any Signal group. The bot auto-discovers all groups it's a member of and refreshes the list dynamically.

## Configuration

All configuration is via environment variables:

| Variable | Required | Default | Description |
|---|---|---|---|
| `SIGNAL_PHONE_NUMBER` | Yes | — | Bot's registered Signal phone number |
| `OPEN_WEBUI_API_KEY` | Yes | — | API key from Open WebUI |
| `SIGNAL_CLI_SOCKET` | No | `$XDG_RUNTIME_DIR/signal-cli/socket` | signal-cli daemon unix socket |
| `SIGNAL_CLI_TCP` | No | | signal-cli daemon `host:port`; takes precedence over the socket |
| `DM_ALLOW` | No | *(none)* | Numbers or UUIDs allowed to DM the bot, comma separated, or `*` for anyone |
| `BOT_UUID` | No | from `listAccounts` | The bot account's UUID, for mentions that carry no number |
| `READ_RECEIPTS` | No | `true` | Send read receipts for messages the bot answers |
| `OPEN_WEBUI_URL` | No | `http://open-webui:8080` | Open WebUI URL |
| `OLLAMA_MODEL` | No | `gpt-oss:20b` | Default LLM model |
| `SCHEDULE` | No | `weekly` | `daily`, `weekly`, or `monthly` |
| `SUMMARY_PROMPT` | No | *(built-in)* | Custom system prompt for summarization |

## Project Structure

```
signal-bot-crawly/
├── Cargo.toml              # Zero dependencies, optimized release profile
├── Dockerfile              # Multi-stage Alpine build (~3MB final image)
├── docker-compose.yml      # signal-cli daemon + bot services
├── deploy/                 # signal-cli image, systemd user units, env template
├── src/
│   ├── main.rs             # Startup and arguments
│   ├── bot.rs              # Event loop, command routing, handlers
│   ├── rpc.rs              # JSON-RPC client for the signal-cli daemon
│   ├── config.rs           # Environment variable configuration
│   ├── http.rs             # Pure TcpStream HTTP/1.1 client (GET/POST, chunked, auth)
│   ├── json.rs             # Structured JSON parser + key-extractor reader
│   ├── signal.rs           # Envelope parsing, sends, text styles, groups
│   ├── webui.rs            # Open WebUI client (chat, search, image gen, model listing)
│   ├── scheduler.rs        # Cron-like scheduling with UTC date math
│   ├── crypto.rs           # ChaCha20 (RFC 8439) for at-rest state encryption
│   ├── store.rs            # Encrypted key-value store (group → model mappings)
│   ├── memory.rs           # Ephemeral conversation sessions (DM chat, stay mode)
│   └── base64.rs           # Base64 encoder for image attachments
└── tests/
    └── integration.rs      # Integration tests (requires running Ollama)
```

## Development

```bash
# Run all tests (unit tests don't require external services)
cargo test --bin signal-bot-crawly

# Run integration tests (requires Ollama on localhost:11434)
cargo test --test integration

# Lint
cargo clippy

# Build optimized release binary
cargo build --release
```

## How It Works

1. **Startup**: Loads config, connects to the signal-cli daemon, subscribes to messages, fetches all groups.
2. **Event loop**: signal-cli pushes each message as a JSON-RPC notification; between messages, a one-second tick runs stay mode, scheduled summaries and image replies.
3. **Mention detection**: Checks the message's own `mentions` array (not a quoted message's) for the bot's number or UUID.
4. **Command parsing**: Strips the U+FFFC mention placeholder, matches against known commands.
5. **Execution**: Routes to the appropriate handler (summarize, search, imagine, models, use, help).
6. **Response**: Sends results back to the group via Signal, including formatted text and image attachments.
7. **Scheduled runs**: At the configured interval, summarizes all accumulated messages across all groups.
8. **Group refresh**: Dynamically discovers new groups when receiving messages from unknown group IDs.

## License

[AGPLv3](LICENSE)
