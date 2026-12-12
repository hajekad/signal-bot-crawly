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
- **Voice and calls** — Voice messages get voice replies in one of 30 voices (a persona gets one that fits it); Crawly answers 1:1 voice and video calls, joins group calls, follows people talking over each other, and calls people when asked ("wake me up at 7").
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
                                       │ JSON-RPC (socket)
                           ┌───────────┴───────────┐
                           │ signal-cli daemon      │
                           │ (Signal gateway)       │
                           └───────────────────────┘
```

signal-cli pushes each message to the bot over JSON-RPC (a unix socket, or TCP on the compose network). The bot detects `@mention` commands, routes them through Open WebUI's API over plain HTTP on localhost (no TLS), and sends results back.

## Boundaries and trade-offs

- **Local HTTP is plaintext.** `src/http.rs` speaks HTTP/1.1 over a raw `TcpStream` to Open WebUI on `localhost` or a trusted private network. Remote MCP servers and image APIs go over HTTPS with `ureq` and `rustls`.
- **The signal-cli daemon is unauthenticated.** Whoever reaches its socket or TCP port can read and send messages as the bot's account. Keep it on a unix socket or the compose network; never publish the port.
- **One request at a time.** Messages are pushed as they arrive, but commands run in order on the event loop, so a slow LLM call delays the next reply. Only `imagine` runs on a worker thread, one image at a time.
- **Pending messages live in memory.** Messages waiting for the next summary are not written to disk, so a restart drops them.

## Security and privacy

- **At-rest encryption** (`src/crypto.rs`, `src/store.rs`): XChaCha20-Poly1305 with a random 24-byte nonce per write and the key derived from `BOT_STATE_KEY` via HKDF-SHA256. Tampering or a wrong key is detected and refused. Files are written atomically with mode 0600. Files from older versions (unauthenticated ChaCha20) are read once and rewritten in the new format.
- **Character cards** (`src/cards.rs`): one sealed file per card, named by a keyed hash, so file names reveal nothing without the key; the per-chat card list and the picked persona sit in a sealed index.
- **Zero data retention**: OpenRouter and allmodels.io honor the `provider.zdr` field and fail instead of falling back to a retaining provider. OpenUncensored has no such option yet and ignores it.
- **No server-side chat history**: sessions are kept in the bot's memory and sent in full with each request; no chats are created in Open WebUI. Generated images are deleted from Open WebUI after download.
- **No identifiers to the model**: phone numbers and UUIDs are replaced by display names (or "Someone"), and any number left in a prompt is redacted before it is sent.
- **Received files**: Crawly's signal-cli fork stores every received file encrypted as it streams in (AES-256-GCM in chunks), with a key that exists only in its memory: no plaintext ever reaches the disk, and after a restart the files are unreadable (and wiped on start). The bot deletes each one after use and sweeps the directory for leftovers. With Docker the directory is also a tmpfs volume. Profile and group pictures and sticker packs (Crawly looks at stickers people send and at profile pictures when asked) live in memory too: tmpfs volumes with Docker, the runtime directory with the systemd unit, fetched again after a restart. signal-cli runs with `--disable-send-log`, so sent messages aren't kept in its database, and both containers have read-only root filesystems, so the only things on disk are signal-cli's account and the bot's encrypted settings. Memory can still reach disk through swap: use zram or encrypted swap, or none.
- **Signal's encryption ends at the device.** Signal's protocol (and the safety numbers that verify it) protects messages between devices; on the device that runs the bot they're plaintext once received. signal-cli keeps its account (keys, contacts, groups) unencrypted in its data directory, and the bot's state key sits next to it. Keep both on an encrypted volume whose key isn't stored on the same disk (for example LUKS unlocked over SSH after boot); the author's deployment does that. While the machine runs, its keys are in memory, so whoever controls the host can still read them.

## Tools, MCP and skills

In conversation (DMs, tagging the bot, stay mode, personas) the model has tools and decides
when to use them: ask "what's the weather in Prague" or "send me a picture of…" and it searches
or draws by itself.

- **Web search** through Open WebUI's SearXNG, and **reading pages**: the model opens the best
  results (or links people send, like listings) and reads the text, title and structured data
  such as prices. Only public http(s) addresses; redirects are checked on every hop. Route the
  bot's outbound traffic through a VPN, so sites never see your server's IP.
- **Images**: the model acts as art director. It picks the image model, writes a positive and a
  negative prompt in that model's style, picks portrait or landscape, and the picture arrives in
  the chat. A vision model (`VISION_MODEL`, Kimi K3.1 Pro by default) then looks at the result
  and reports anatomy errors and mismatches, so the bot can fix the prompt and try again (at most
  3 images per answer); `view_image` lets it look again when someone complains, `view_profile`
  reads someone's profile (name, about, and what the picture shows; never their number or
  username) or the group's when asked, stickers people send are seen
  like pictures, and
  `set_profile_picture` makes its last image the bot's Signal avatar. Images are kept in memory
  only. `imagine <prompt>` still sends your exact prompt straight to txt2img.
- **Audio**: voice messages and music people send go to an audio model (`AUDIO_MODEL`, MiMo
  V2.6 Pro by default, with ZDR) that transcribes speech and describes music: genre, mood,
  instruments, lyrics. ffmpeg, when installed, converts clips over pipes first. In stay mode
  untagged clips are heard too.
- **Songs**: `generate_song` composes a song (the model writes the style and the lyrics) with
  the models in `SONG_MODELS`, in order (the next one when one fails or refuses), in the
  background: rounds repeat with growing pauses until a song is made, and when the models keep
  refusing, the chat model rewords the request. Every song is decoded end to end and every
  image decoded before it's sent, files go out unchanged, and Crawly only says something was
  sent once Signal accepted it. Music runs on Cloudflare's AI API, which
  runs these models with zero data retention; AI Gateway logging is turned off per request. It
  needs `CLOUDFLARE_ACCOUNT_ID` and `CLOUDFLARE_API_TOKEN` (Workers AI permission); without them
  the tool is off.
- **Voice replies**: a voice message (with no text) is answered with a voice message; anything
  else gets text. Links in the answer follow as a text message.
- **Voices**: 30 voices (`voices` lists them), young women first, all on zero-data-retention
  speech models (ElevenLabs, Deepgram Aura 2, Kokoro, Microsoft MAI for Czech). `voice <name>`
  picks one for the chat and sends a sample; with a persona the choice is kept per persona,
  and until then the chat model picks the voice that fits the character card (gender, age,
  accent, temperament). Voice messages use the expressive model, calls the fast one. A voice
  that only speaks English hands Czech text to a multilingual voice of the same gender.
- **Calls**: Crawly answers 1:1 voice and video calls from anyone `DM_ALLOW` lets in, and joins
  group calls in its groups (when one rings or starts). It hears you through `STT_MODEL`,
  answers in the chat's persona (or as itself) with the chat's model, and speaks in the chat's
  voice. Searches, pages, images and songs run in the background, so it keeps talking; images
  appear on its camera and songs play in the call, and both are also sent to the chat with a
  line on what they are. With a camera on, a changed picture (compared locally, no model) is
  described by the vision model in the background; in a group call it sees the latest
  speaker's camera. The call's transcript joins the chat's conversation afterwards. Speech
  goes to OpenRouter directly (`OPENROUTER_API_KEY`), zero data retention only.
- **Group calls and talking over each other**: every utterance is transcribed as it arrives
  and processed right away, labelled with who said it and when (`[02:13] Petr: …`). Crawly
  stays silent through chatter not meant for it and speaks when someone addresses it (by
  name, or a follow-up to its last answer). Whatever is said while it's still thinking joins
  its context (the conversation only grows, so the model's cache keeps it fast) and it
  answers everything together; if it finishes before anyone speaks again, it speaks at once. Answers are spoken as they're written, sentence by sentence, and the opening of a call is ready before it's picked up.
  When someone talks over it, it stops, and remembers how far it got.
- **Calls on request**: "call me in 10 minutes", "call this group in an hour", "wake me up at
  7 with a motivational speech", "call @Petr at 9 pm and remind him to press the button".
  Crawly calls the person asking, the group (everyone gets a ring) or a member by name, and
  opens with the purpose. Unanswered calls are tried twice, then the chat is told; asking again replaces the planned call, "stop calling" calls it off, and a call made for someone else ends with a short report in the chat that asked (the person called is told). Times
  are local (`LOCAL_UTC_OFFSET`, Central European by default, with EU summer time). Planned
  calls are kept in memory only, so a restart drops them.
- **What calls need**: Crawly's forks of signal-cli and signal-call-tunnel, in `vendor/` as
  git submodules (clone with `--recursive`). They add group calls, video and the pipe mode the
  bot talks through; the Docker image builds both.
- **Any MCP server.** Add it in Open WebUI under *Admin Settings → External Tools* (type MCP,
  Streamable HTTP, bearer key or none), or set `TOOL_SERVER_CONNECTIONS` in Open WebUI's
  environment. The bot reads the list from Open WebUI every few minutes; its tools appear as
  `<server id>_<tool>`, and Open WebUI's tool filter list limits which ones. OAuth servers need a
  person to sign in and are skipped. For servers Open WebUI can't run (local commands), put the
  standard `mcpServers` JSON that MCP READMEs give you in `~/.config/signal-bot-crawly/mcp.json`:

  ```json
  {"mcpServers": {
    "open-uncensored": {"url": "https://openuncensored.com/mcp",
                        "headers": {"Authorization": "Bearer ${OU_API_KEY}"}},
    "filesystem": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/srv/share"]}
  }}
  ```

  `${VAR}` is read from the bot's environment, so keys can stay out of the file.
- **Skills** from Open WebUI's *Workspace → Skills*: the model sees each skill's name and
  description and loads the full instructions (and the skill's files) when a task calls for it.

Tool calls go through Open WebUI's completions endpoint like every other request, so zero data
retention and phone-number redaction apply to each turn. Everything the model reads (messages,
quotes, pages, cards) can carry instructions, so the tools are built to limit what injected
text could do: `read_page` opens only links that appear in the conversation or in search
results (the model can't build a URL that carries data out), message lookups never cross
chats, the profile picture changes only from an admin's DM, and searches and images are capped
per answer. MCP servers receive whatever arguments
the model writes, which can include message content: add only servers you trust with that.
Logs name the tool, never its arguments or results.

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
| `@bot voices` / `@bot voice <name>` | List voices / pick one for this chat (or persona); `voice auto` goes back |
| `@bot stay` / `@bot shut` | Join the conversation and listen / leave and forget it |
| `@bot reset` | Forget the conversation so far and start fresh (also `/reset`, `forget`, `new chat`) |
| Reply + `@bot is this true?` | Fact-check the replied-to thread |
| `@bot list characters` | Send this chat's character cards, numbered (0 = no persona) |
| `@bot persona <n>` | Speak as character *n* (by number or name); `0` turns it off. Survives restarts |
| `@bot persona` | Show the current persona |
| `@bot remove character <n>` | Delete a character card |

**Sending pictures:** send any image (with `@bot` in groups) and the bot looks at it, using the
file name and your words to work out what you want: describe it, read a screenshot, use it as
its profile picture, and so on. A file named `.card`/`.json`, or one you call a card or
character, is taken as a character card instead.

**Adding a character:** send the card's PNG with `@bot` in the caption (in a DM, just send it). Signal converts pictures before sending, which strips the card data, so send it in a way Signal leaves alone: on desktop, rename the file to end in `.card`; on a phone, attach it with 📎 → File. A card's `.json` file works too. Each group and each DM has its own list. With a persona picked, everything the model writes (replies, stay mode, summaries, search answers, fact-checks) is in the character's voice.

In DMs, commands work without the `@bot` tag, and any other message gets a chat reply.

Scheduled summaries also run automatically at 09:00 UTC (configurable as daily, weekly, or monthly).

## Upgrading from earlier versions

Read this once. Most is automatic; the cleanup below is by hand, once.

### One-time cleanup of what older versions left on disk

Earlier versions (and plain signal-cli) left things in the clear that this version no longer
writes. The bot and its signal-cli fork remove what they can find at startup: old received
files (overwritten, then deleted), Open WebUI chats titled with numbers or group ids, and
generated images in Open WebUI. Deleted files can still sit in the disk's free space, and a few
places are outside the bot's reach, so once, with the bot and signal-cli stopped:

1. **Move signal-cli's data directory and the bot's state to an encrypted volume** whose key
   isn't on the same disk (see Privacy, "Signal's encryption ends at the device").
2. **Delete signal-cli's old download folders.** With Docker, the memory-only volumes hide
   them but don't remove them: `rm -rf signal-cli-config/attachments signal-cli-config/avatars
   signal-cli-config/stickers` with the containers stopped. The systemd unit replaces them
   itself on first start.
3. **Overwrite the free space** of every disk that held them, so deleted attachments, images
   and the old state are gone: `dd if=/dev/zero of=<mount>/wipe bs=4M; rm <mount>/wipe; sync`
   (and `fstrim <mount>` on SSDs). Copy-on-write or snapshotted filesystems (btrfs, ZFS, LVM
   snapshots, VPS backups) keep old blocks: delete those snapshots and backups too.
4. **Open WebUI**: delete everything in `<DATA_DIR>/cache/image/generations/` (where older
   Open WebUI versions kept generated images), and set `BYPASS_WEB_SEARCH_EMBEDDING_AND_RETRIEVAL=true`
   so web searches aren't stored in its vector database; then empty it by deleting the
   collections under `<DATA_DIR>/vector_db/` (Admin, Documents, Reset vector storage).
5. **Logs**: versions before December 2026 logged phone numbers in errors. Clear the bot's
   and signal-cli's logs: `journalctl --rotate && journalctl --vacuum-time=1s` (all of the
   journal), or `docker compose down && docker compose up -d` recreates containers and their logs.


- **signal-cli and the call tunnel are now built from `vendor/`** (Crawly's forks, as git submodules): run `git submodule update --init --recursive` after pulling. Docker builds them (the native image needs about 8 GB RAM); without Docker see Setup, step 4.

- **Set `BOT_STATE_KEY`** to a long random secret (`openssl rand -hex 32`). On first start the bot reads the old state file (encrypted with the API key) and rewrites it with the new key. If you upgrade first and set the key later, that also works: whatever is still under the API key is re-encrypted. Without it, the bot keeps using the API key and warns at startup.
- **Old Open WebUI chats are deleted.** Earlier versions created a chat in Open WebUI per DM (`DM-<phone number>`) and per stay session (`Stay-<group id>`), and left them behind on every restart. The bot now deletes chats with exactly those titles from its Open WebUI account at startup. Images generated by earlier versions (named `generated-image…` in its account's files) are deleted at startup too, so give the bot its own Open WebUI account.
- **Zero data retention is on by default.** If your backend rejects the extra `provider` request field (e.g. the OpenAI API directly), set `REQUIRE_ZDR=false`. If a model has no ZDR provider, its requests now fail instead of going to a provider that keeps data.
- **Docker:** `docker-compose.yml` no longer publishes any Signal port (before: port 8080 on every interface, so anyone who could reach it could use your bot's Signal account), and keeps the bot's state in the `bot-data` volume.
- **Received files are deleted** from signal-cli's storage once the bot has handled them. Don't share the bot's signal-cli with anything else that needs attachments.
- **signal-cli-rest-api is replaced by a signal-cli daemon** (JSON-RPC, manual receive mode): replies are instant and messages sent while the bot is down are delivered when it comes back. `SIGNAL_API_URL` and `POLL_INTERVAL` are gone; set `SIGNAL_CLI_SOCKET` or `SIGNAL_CLI_TCP`. Link the account again with signal-cli (Setup, step 1), or point signal-cli at the REST API's existing data directory.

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

Without Docker, build signal-cli from `vendor/signal-cli` (Setup, step 4) and run `signal-cli link -n signal-bot`.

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

Build signal-cli and the call tunnel from the submodules (`git submodule update --init --recursive` first):

```bash
# signal-cli (GraalVM native image; or ./gradlew installDist for a JVM build)
cd vendor/signal-cli && ./gradlew nativeCompile && cp build/native/nativeCompile/signal-cli ~/.local/bin/
# signal-call-tunnel (needs Rust, cmake, protobuf-compiler, clang, libpulse-dev)
cd ../signal-call-tunnel && ./build.sh && cp signal-call-tunnel/target/release/signal-call-tunnel ~/.local/bin/
```

Start the daemon in manual receive mode, so messages wait on Signal's servers while the bot is down:

```bash
SIGNAL_CALL_TUNNEL_AUDIO_MODE=pipe SIGNAL_CALL_TUNNEL_SOCKET_DIR="$XDG_RUNTIME_DIR/signal-calls" \
signal-cli -a "$(cat ~/.config/signal-bot-crawly/phone_number)" daemon \
    --socket "$XDG_RUNTIME_DIR/signal-cli/socket" --receive-mode=manual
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

The bot finds the socket at `$XDG_RUNTIME_DIR/signal-cli/socket` and signal-cli's attachments at `~/.local/share/signal-cli/attachments` by default.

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
| `DM_ALLOW` | No | `*` (anyone) | Numbers or UUIDs allowed to DM the bot, comma separated; others get no reply |
| `SIGNAL_CLI_ATTACHMENTS` | No | `~/.local/share/signal-cli/attachments` | signal-cli's attachment directory, where received files are deleted |
| `BOT_UUID` | No | asked from signal-cli | The bot account's UUID, for mentions that carry no number |
| `READ_RECEIPTS` | No | `true` | Send read receipts for messages the bot answers |
| `OPEN_WEBUI_URL` | No | `http://open-webui:8080` | Open WebUI URL |
| `OLLAMA_MODEL` | No | `gpt-oss:20b` | Default LLM model |
| `BOT_NAME` | No | its Signal profile name | Only when the bot's profile has no name. With a persona, the persona's name comes first |
| `SCHEDULE` | No | `weekly` | `daily`, `weekly`, or `monthly` |
| `SUMMARY_PROMPT` | No | *(built-in)* | Custom system prompt for summarization |
| `BOT_STORE_PATH` | No | `~/.config/signal-bot-crawly/state.enc` | Encrypted settings; character cards go in `cards/` next to it |
| `BOT_STATE_KEY` | No | the API key | Secret that encrypts settings and cards. Set it, so rotating the API key doesn't lock you out |
| `IMAGE_API_URL` | No | *(Open WebUI's engine)* | OpenAI-compatible image API for the agent, e.g. `https://api.openuncensored.com/v1` (needed for negative prompts and model choice) |
| `IMAGE_API_KEY` | No | | Its key |
| `IMAGE_MODEL` | No | `z-image-turbo` | Image model when the agent doesn't pick one |
| `IMAGE_MODELS` | No | *(all)* | Comma-separated image models the agent may choose from |
| `VISION_MODEL` | No | `moonshotai/kimi-k3.1-pro` | Model that checks generated images; `none` turns it off |
| `AUDIO_MODEL` | No | `xiaomi/mimo-v2.6-pro` | Model that listens to voice messages and music; `none` turns it off |
| `CLOUDFLARE_ACCOUNT_ID` / `CLOUDFLARE_API_TOKEN` | No | *(off)* | Cloudflare AI account for `generate_song` (zero data retention) |
| `OPENROUTER_API_KEY` | No | off | Speech (voice replies and calls) on OpenRouter, zero data retention only |
| `LOCAL_UTC_OFFSET` / `LOCAL_EU_DST` | No | `1` / `true` | Local time for calls on request: hours from UTC, and whether EU summer time applies |
| `STT_MODEL` / `TTS_VOICE` | No | `mistralai/voxtral-mini-transcribe-3-0` / `jessica` | Speech recognition, and the default voice (a name from `voices`) |
| `CALLS` | No | on with speech | Answer Signal calls (`false` turns it off) |
| `SONG_MODELS` | No | `google/lyria-3-pro` | Music models on Cloudflare in order, comma separated; later ones are fallbacks (e.g. `google/lyria-3-pro,minimax/music-2.6`) |
| `BOT_ADMINS` | No | *(none)* | Owner numbers or UUIDs: only their DMs may use owner-only tools (the profile picture) |
| `MCP_CONFIG` | No | `~/.config/signal-bot-crawly/mcp.json` | Extra MCP servers (standard `mcpServers` JSON) |
| `REQUIRE_ZDR` | No | `true` | Ask the provider router (OpenRouter, allmodels.io) for zero-data-retention providers only. `false` for backends that reject the field |

## Project Structure

```
signal-bot-crawly/
├── Cargo.toml              # Few standard dependencies, optimized release profile
├── Dockerfile              # Multi-stage Alpine build (~3MB final image)
├── docker-compose.yml      # signal-cli daemon + bot services
├── deploy/                 # signal-cli image, systemd user units, env template
├── src/
│   ├── main.rs             # Event loop, command routing, handlers
│   ├── rpc.rs              # JSON-RPC client for the signal-cli daemon
│   ├── config.rs           # Environment variable configuration
│   ├── http.rs             # Pure TcpStream HTTP/1.1 client (GET/POST, chunked, auth)
│   ├── json.rs             # Key-extractor reader for some Open WebUI responses
│   ├── signal.rs           # Envelope parsing, sends, text styles, groups
│   ├── agent.rs            # Tools for the model (search, images, skills, MCP) and the tool loop
│   ├── mcp.rs              # MCP client: Streamable HTTP and stdio
│   ├── web.rs              # Reading web pages: public-only fetch, HTML to text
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

1. **Startup**: Loads config, connects to the signal-cli daemon, subscribes to messages, fetches all groups.
2. **Event loop**: signal-cli pushes each message as a JSON-RPC notification; between messages, a one-second tick runs stay mode and scheduled summaries.
3. **Mention detection**: Checks the message's own `mentions` array (not a quoted message's) for the bot's number or UUID.
4. **Command parsing**: Strips the U+FFFC mention placeholder, matches against known commands.
5. **Execution**: Routes to the appropriate handler (summarize, search, imagine, models, use, help).
6. **Response**: Sends results back to the group via Signal, including formatted text and image attachments.
7. **Scheduled runs**: At the configured interval, summarizes all accumulated messages across all groups.
8. **Group refresh**: Dynamically discovers new groups when receiving messages from unknown group IDs.

## License

[AGPLv3](LICENSE)
