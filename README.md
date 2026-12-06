<p align="center">
  <h1 align="center">Signal Bot Crawly</h1>
  <p align="center">
    A small Rust bot that brings AI capabilities to Signal group chats — powered by Open WebUI.
  </p>
  <p align="center">
    <strong>Chat Summaries</strong> &bull; <strong>Web Search</strong> &bull; <strong>Image Generation</strong> &bull; <strong>Multi-Model Support</strong> &bull; <strong>Character Personas</strong>
  </p>
</p>

---

## Status

Running in a private group since March 2026. Deployed via the included `Dockerfile`.

## Overview

Signal Bot Crawly is a self-hosted Signal messenger bot written in Rust with a handful of well-known crates (serde_json, RustCrypto, regex, base64). It acts as middleware between Signal and [Open WebUI](https://github.com/open-webui/open-webui), giving your group chats access to LLM summarization, web search (via SearXNG), and image generation (via ComfyUI) — all running locally on your own hardware.

### Key Features

- **Few, standard dependencies** — `serde_json`, RustCrypto (`chacha20poly1305`, `hkdf`, `sha2`), `regex`, `base64`. HTTP to the local services and the scheduler are hand-written.
- **Character personas** — Upload Tavern character cards (V1/V2/V3 PNGs, as from Character Tavern or SillyTavern) per chat and have the bot speak as one of them; lorebooks, macros and prompt order follow SillyTavern.
- **Chat summaries** — On-demand or scheduled (daily/weekly/monthly) summaries of group conversations, attributed by speaker name.
- **Web search** — Query the web through SearXNG with AI-summarized results.
- **Image generation** — Generate images from text prompts via ComfyUI, sent as Signal attachments.
- **Per-group model selection** — Each group can use a different LLM model.
- **Auto-discovery** — Automatically monitors all groups the bot is a member of, with dynamic refresh.
- **Privacy-first** — Every LLM request asks the provider router for zero data retention (`"provider": {"zdr": true, "data_collection": "deny"}`). Conversations live only in memory; settings and character cards are encrypted at rest with XChaCha20-Poly1305; received files are deleted from signal-cli right after use; logs carry no message content.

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
                           │ signal-cli-rest-api    │
                           │ (Signal gateway)       │
                           └───────────────────────┘
```

The bot polls Signal for messages every 30 seconds, detects `@mention` commands, routes them through Open WebUI's API, and sends results back. All communication uses plain HTTP over localhost — no TLS needed.

## Boundaries and trade-offs

- **HTTP is plaintext-only.** `src/http.rs` speaks HTTP/1.1 over a raw `TcpStream`, with no TLS. It is meant for services on `localhost` or a trusted private network (Open WebUI and signal-cli-rest-api). Do not point it at a public endpoint.
- **The old JSON scanner is still used for Signal envelopes.** `src/json.rs` pulls specific keys from the shapes signal-cli-rest-api emits on localhost. Character cards, attachments and LLM responses are parsed with `serde_json`.
- **Polling, not push.** Replies arrive on the next poll tick (`POLL_INTERVAL`, default 10 s).

## Security and privacy

- **At-rest encryption** (`src/crypto.rs`, `src/store.rs`): XChaCha20-Poly1305 with a random 24-byte nonce per write and the key derived from `BOT_STATE_KEY` via HKDF-SHA256. Tampering or a wrong key is detected and refused. Files are written atomically with mode 0600. Files from older versions (unauthenticated ChaCha20) are read once and rewritten in the new format.
- **Character cards** (`src/cards.rs`): one sealed file per card, named by a keyed hash, so file names reveal nothing without the key; the per-chat card list and the picked persona sit in a sealed index.
- **Zero data retention**: OpenRouter and allmodels.io honor the `provider.zdr` field and fail instead of falling back to a retaining provider. OpenUncensored has no such option yet and ignores it.
- **No server-side chat history**: sessions are kept in the bot's memory and sent in full with each request; no chats are created in Open WebUI. Generated images are deleted from Open WebUI after download.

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
| `@bot stay` / `@bot shut` | Join the conversation and listen / leave and forget it |
| Reply + `@bot is this true?` | Fact-check the replied-to thread |
| `@bot list characters` | Send this chat's character cards, numbered (0 = no persona) |
| `@bot persona <n>` | Speak as character *n* (by number or name); `0` turns it off. Survives restarts |
| `@bot persona` | Show the current persona |
| `@bot remove character <n>` | Delete a character card |

**Adding a character:** send the card's PNG with `@bot` in the caption (in a DM, just send it). Signal converts pictures before sending, which strips the card data, so send it in a way Signal leaves alone: on desktop, rename the file to end in `.card`; on a phone, attach it with 📎 → File. A card's `.json` file works too. Each group and each DM has its own list. With a persona picked, everything the model writes (replies, stay mode, summaries, search answers, fact-checks) is in the character's voice.

In DMs, commands work without the `@bot` tag, and any other message gets a chat reply.

Scheduled summaries also run automatically at 09:00 UTC (configurable as daily, weekly, or monthly).

## Upgrading from earlier versions

Nothing to do by hand, but read this once:

- **Set `BOT_STATE_KEY`** to a long random secret (`openssl rand -hex 32`). On first start the bot reads the old state file (encrypted with the API key) and rewrites it with the new key. If you upgrade first and set the key later, that also works: whatever is still under the API key is re-encrypted. Without it, the bot keeps using the API key and warns at startup.
- **Old Open WebUI chats are deleted.** Earlier versions created a chat in Open WebUI per DM (`DM-<phone number>`) and per stay session (`Stay-<group id>`), and left them behind on every restart. The bot now deletes chats with exactly those titles from its Open WebUI account at startup. Images generated by earlier versions stay in Open WebUI's files; delete them in the admin UI if you care.
- **Zero data retention is on by default.** If your backend rejects the extra `provider` request field (e.g. the OpenAI API directly), set `REQUIRE_ZDR=false`. If a model has no ZDR provider, its requests now fail instead of going to a provider that keeps data.
- **Docker:** `docker-compose.yml` now publishes the Signal API on `127.0.0.1` only (before: every interface, so anyone who could reach port 8080 could use your bot's Signal account), and keeps the bot's state in the `bot-data` volume.
- **Received files are deleted** from signal-cli's storage once the bot has handled them. Don't share the bot's signal-cli-rest-api with anything else that needs attachments.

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

### 1. Start signal-cli-rest-api

```bash
docker compose up -d signal-api
```

This starts the [signal-cli-rest-api](https://github.com/bbernhard/signal-cli-rest-api) container which acts as a gateway between the bot and the Signal network.

### 2. Link a Signal account

You need a dedicated Signal account for the bot (a separate phone number).

Open the QR code link in your browser:

```
http://localhost:8080/v1/qrcodelink?device_name=signal-bot
```

On the phone with the bot's Signal account:

1. Open Signal
2. Go to **Settings → Linked Devices**
3. Tap **"+"** (Link New Device)
4. Scan the QR code from the browser

Verify the account is linked:

```bash
curl http://localhost:8080/v1/accounts
# Should return: ["+1234567890"]
```

### 3. Generate an Open WebUI API key

1. Open **http://localhost:3000** and log in
2. Click your **profile avatar** (bottom-left)
3. Go to **Settings → Account**
4. Scroll to **API Keys** and click **"+"**
5. Copy the generated key

### 4. Store credentials

```bash
mkdir -p ~/.config/signal-bot-crawly

# Store your Open WebUI API key
echo -n "your-api-key-here" > ~/.config/signal-bot-crawly/api_key
chmod 600 ~/.config/signal-bot-crawly/api_key

# Store your bot's phone number
echo -n "+1234567890" > ~/.config/signal-bot-crawly/phone_number
chmod 600 ~/.config/signal-bot-crawly/phone_number
```

### 5. Start the bot

#### Option A: Run directly

```bash
export SIGNAL_API_URL=http://localhost:8080
export OPEN_WEBUI_URL=http://localhost:3000
export OPEN_WEBUI_API_KEY=$(cat ~/.config/signal-bot-crawly/api_key)
export SIGNAL_PHONE_NUMBER=$(cat ~/.config/signal-bot-crawly/phone_number)
export OLLAMA_MODEL=dolphin-mistral
export SCHEDULE=weekly

cargo run --release
```

#### Option B: Run with Docker Compose

Edit `docker-compose.yml` with your values:

```yaml
- SIGNAL_PHONE_NUMBER=+1234567890
- OPEN_WEBUI_API_KEY=your-api-key-here
- OLLAMA_MODEL=dolphin-mistral
```

Then:

```bash
docker compose up -d
```

### 6. Add the bot to Signal groups

Add the bot's phone number to any Signal group. The bot auto-discovers all groups it's a member of and refreshes the list dynamically.

## Configuration

All configuration is via environment variables:

| Variable | Required | Default | Description |
|---|---|---|---|
| `SIGNAL_PHONE_NUMBER` | Yes | — | Bot's registered Signal phone number |
| `OPEN_WEBUI_API_KEY` | Yes | — | API key from Open WebUI |
| `SIGNAL_API_URL` | No | `http://signal-api:8080` | signal-cli-rest-api URL |
| `OPEN_WEBUI_URL` | No | `http://open-webui:8080` | Open WebUI URL |
| `OLLAMA_MODEL` | No | `gpt-oss:20b` | Default LLM model |
| `SCHEDULE` | No | `weekly` | `daily`, `weekly`, or `monthly` |
| `SUMMARY_PROMPT` | No | *(built-in)* | Custom system prompt for summarization |
| `BOT_STORE_PATH` | No | `~/.config/signal-bot-crawly/state.enc` | Encrypted settings; character cards go in `cards/` next to it |
| `BOT_STATE_KEY` | No | the API key | Secret that encrypts settings and cards. Set it, so rotating the API key doesn't lock you out |
| `REQUIRE_ZDR` | No | `true` | Ask the provider router (OpenRouter, allmodels.io) for zero-data-retention providers only. `false` for backends that reject the field |

## Project Structure

```
signal-bot-crawly/
├── Cargo.toml              # Few standard dependencies, optimized release profile
├── Dockerfile              # Multi-stage Alpine build (~3MB final image)
├── docker-compose.yml      # signal-api + bot services
├── src/
│   ├── main.rs             # Event loop, command routing, orchestration
│   ├── config.rs           # Environment variable configuration
│   ├── http.rs             # Pure TcpStream HTTP/1.1 client (GET/POST, chunked, auth)
│   ├── json.rs             # Hand-written key-extractor JSON reader
│   ├── signal.rs           # Signal API client (groups, messages, mentions, attachments)
│   ├── webui.rs            # Open WebUI client (chat, search, image gen, model listing)
│   ├── scheduler.rs        # Cron-like scheduling with UTC date math
│   ├── crypto.rs           # XChaCha20-Poly1305 sealing (+ legacy ChaCha20 reader)
│   ├── store.rs            # Encrypted key-value store and sealed files
│   ├── memory.rs           # In-memory conversation sessions (DM chat, stay mode)
│   ├── tavern.rs           # Character cards: PNG reading, macros, lorebook, prompt building
│   └── cards.rs            # Per-chat encrypted character card storage and persona choice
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

1. **Startup** — Loads config, resolves the bot's UUID via the Signal API, fetches all groups, clears stale messages.
2. **Poll loop** — Every 30 seconds, fetches new messages from Signal (destructive read — messages are consumed).
3. **Mention detection** — Checks the `mentions` array in each message envelope for the bot's UUID.
4. **Command parsing** — Strips the U+FFFC mention placeholder, matches against known commands.
5. **Execution** — Routes to the appropriate handler (summarize, search, imagine, models, use, help).
6. **Response** — Sends results back to the group via Signal, including formatted text and image attachments.
7. **Scheduled runs** — At the configured interval, summarizes all accumulated messages across all groups.
8. **Group refresh** — Dynamically discovers new groups when receiving messages from unknown group IDs.

## License

[AGPLv3](LICENSE)
