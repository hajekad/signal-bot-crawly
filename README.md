<h1 align="center">Signal Bot Crawly</h1>

<p align="center">
  A self-hosted AI member for your Signal chats: it talks, sees, listens, speaks, draws, makes
  music, joins calls and calls you back.<br>
  Bring your own keys. Chat history stays in memory by default.
</p>

---

**Telegram text support is experimental and opt-in.** Telegram bot chats are not
end-to-end encrypted. Telegram can read and store both sides of the conversation.
See [Telegram setup](#telegram-text-only) before enabling it. The Signal instructions below
remain the default.

Crawly is a Signal account run by a small Rust program on your own server. Add it to a group
or message it directly, and it takes part like a person would: it answers when you tag it or
say its name, follows the conversation, looks at the pictures and stickers you send, listens to
voice messages, replies with its voice, picks up voice and video calls, joins group calls, and
calls you when you ask it to.

It brings no models or accounts of its own. You connect it to the services you already use
through open standards:

| Standard | Used for |
|---|---|
| [Open WebUI](https://github.com/open-webui/open-webui) API (OpenAI-compatible chat completions) | Every model call: chat, summaries, vision, listening to audio. Any model behind Open WebUI works, local (Ollama, llama.cpp, vLLM) or hosted |
| OpenAI-compatible image API (`/images/generations`) | Pictures (or Open WebUI's own image engine) |
| OpenAI-compatible audio API (`/audio/transcriptions`, `/audio/speech`) | Hearing and speaking: voice replies and calls |
| [Model Context Protocol](https://modelcontextprotocol.io) (Streamable HTTP and stdio) | Any extra tools you want it to have |
| Open WebUI skills | Instructions and files the model loads when a task needs them |
| Tavern character cards (V1, V2, V3) | Personas, with lorebooks and macros as SillyTavern uses them |
| Signal (via a [signal-cli](https://github.com/AsamK/signal-cli) fork) | Messages, voice notes, stickers, 1:1 and group calls |

## What it can do

### Conversation

- **In a DM** every allowed sender can talk to the bot without a mention.
- **In a group** it answers tags and replies to its own messages even without `stay`.
  With `stay` it also answers ordinary conversation once per burst, after four seconds
  of quiet. Addressing it by name during `stay` skips that wait. Stay switches off on `shut`
  or after six quiet minutes. After three replies in a minute it holds the next group answer
  and incorporates new messages while waiting.
- **Group conversation is real and ongoing.** The character participates as a peer
  and takes people at face value. Only a persona that explicitly calls for roleplay
  changes that default. A pause, agreement or completed task doesn't imply
  anyone is leaving or waiting. An opening
  address, a mention inside the sentence and a swipe target are separate cues. A swipe
  doesn't redirect a command addressed to another person.
- **In ordinary `stay` conversation**, Crawly reads the whole exchange and responds in
  its own voice. An observation, opinion or reaction can stand on its own. If the last
  message opens with a Signal tag for someone else, the default swipe stays on the
  latest message in that burst without an opening tag, when available. A direct
  question to Crawly still takes priority.
- **Replies follow a message graph** keyed by chat, author and timestamp. Crawly follows each
  quote back to its oldest known ancestor and distinguishes sibling branches from mentions.
  Nearest context uses shortest paths with cost `1 / strength` per hop. A quote contributes
  3, a correction or contradiction 2, continuation 1.5, topic overlap up to 1, and a matching
  mention adds 0.5. The bot can swipe-reply to any visible original it retrieves in
  the same chat, even days later. Inferred links never set reply targets. If the original is unavailable,
  Crawly marks the gap. It doesn't reconstruct the message from a quoted copy.
- **Recall** combines keyword matches, words used in similar contexts, graph distance,
  who addressed whom and time. A short correction stays with the discussion it answers.
  Stay controls replies, not collection. With local multilingual memory enabled, a
  related third message can earn a retrieval boost only inside an existing verified
  Signal reply component. Removing a supporting message revokes the connection.
  The model can expand an outline down to the original messages, compare what different
  speakers said, and distinguish when something applied from when it was reported.
  Stable tools and transcript precede changing evidence and drafts for prompt-cache reuse.
  See [Memory design and measurements](MEMORY.md) for the limits and the security review.
- **Chat replies wait for typing indicators** from everyone in the chat to clear, plus ten
  seconds. Messages arriving before delivery update one private draft.
- **It uses tools on its own.** Ask "what's on at the cinema tonight", "draw us as pirates" or
  "call me at 7", and it searches, draws or plans the call itself. No commands needed.
- **Its name** is the Signal profile name set by the self-hoster, with `BOT_NAME`
  as the fallback. Every model, tool turn, call and memory reader speaks for
  that same account. A persona adds a voice and another name it answers to.

### Seeing

- **Pictures**: ordinary pictures, including untagged group photos with stay off, go to the
  configured vision model. The same sealed message records who sent the image, the caption
  and a fallible visual observation. A swipe-reply quotes only the caption. Tag the bot for
  a response in its own voice. `VISION_MODEL=none` disables vision.
- **Videos**: a clip counts as a video even without a caption or a working preview.
  For supported MP4/MOV and WebM/Matroska clips up to 20 MiB, ffmpeg samples up to
  six frames from the opening seconds locally. With vision enabled, the model sees
  that one silent preview. The clip itself is deleted after handling. View-once
  messages are excluded from memory.
- **Stickers** are seen like pictures.
- **Profiles**: ask about someone and it can look at their profile: name, about text and what
  their picture shows, or the group's name and description. Never their phone number or
  username.
- **Web pages**: links people send and the best search results are opened and read, including
  structured data such as prices.

### Making things

- **Images**: the model acts as art director. It picks the image model, writes the prompt (and
  a negative prompt) in that model's style, picks the format, and sends the picture. A vision
  model then checks the result for wrong anatomy or missed details, and Crawly redraws when
  it's off. Blank or broken results are retried, then tried on your other image models, and
  never sent. `imagine <prompt>` skips the art direction and uses your exact words.
- **Songs**: it writes the lyrics and style and produces a full song, sent as an audio file. It
  runs in the background and keeps trying (rewording the request if the music model refuses)
  until the song is made. Can take the last picture in the chat as inspiration.
- **Profile picture**: anyone can ask it to set the chat's last image as the bot's Signal
  avatar by default. Set `BOT_ADMINS` to restrict changes to listed owners' DMs.
- **Memory portrait**: set `MEMORY_MAP_DIR` to an existing private runtime directory to
  have the live graph own the avatar instead. Each chat has a keyed colour.
  Forgotten messages dim to grey until recalled; deleted and
  expired messages disappear. Only the rendered JPEG goes to Signal. Even without labels,
  changing colours, shapes and update times can reveal activity. Old pictures and exported
  snapshots cannot be recalled.
  - Each message has one softly lit node sized by total connection strength.
    Nodes and translucent link segments are drawn back to front. The viewer
    and avatar use the same starting camera angle.
  - Copy `memory.html` from that directory and open it offline. Pause or drag to rotate, scroll to
    zoom, select a colour to isolate its cloud, hover a node to highlight neighbours, and
    double-click to reset. No remote scripts, message bodies, names, chat IDs or timestamps.
  - All live conversations settle together in the memory engine, even when the
    portrait is off. There is one 3D origin and no per-chat anchor. Local topic
    cohesion, relationship strength, participant activity and a chat-local mean
    semantic similarity contribute to a
    common force field. Similar patterns pull together without matching words,
    people or vectors across chats. Positions never influence what a chat can
    recall. No axis represents a metric or time.
    Retrieval links pull both ways with their actual weights, including quote and mention
    bonuses and relationships between successive claims. Revising a claim changes the
    connection between the original messages; it adds no synthetic nodes. Summed pull and weighted degree
    govern motion. Repulsion keeps nodes apart; weak confinement bounds disconnected pieces.
  - Additional visual forces group posts by author, common recipient, messages to and from
    a participant, and exchanges in either direction. DMs have an implicit counterpart;
    groups use explicit mentions and resolved quotes, never adjacency. These forces do
    not add retrieval edges. Dormant records exert no force.
  - The inward arrows compare two simulations from identical starting positions, with
    and without `related_to` pull. Typed links and participant forces remain in both.
  - Each colour filters the same coordinates. At high densities marks can overlap at icon
    resolution; isolate a chat and zoom in the viewer for detail.

### Hearing and speaking

- **Voice messages and music** people send are listened to: speech is transcribed, music is
  described (genre, mood, instruments, lyrics).
- **Voice replies**: a voice message gets a voice message back; links follow as text.
- **30 voices** (`voices` lists them, `voice <name>` picks one for the chat and plays a sample).
  With a persona, the model picks the voice that fits the character card (gender, age, accent,
  temperament) unless you choose one. Voice settings belong to a card in one chat.
  Cards with identical names don't share settings. A voice that only speaks
  English hands other languages to a multilingual voice of the same gender.

### Calls

- **1:1 voice and video calls**: call the bot and talk. It answers in the chat's persona and
  voice. Answers stream in small spoken chunks as they're written, and the greeting is ready
  before you pick up. Provider prompt caching and sticky routing are used across turns; repeated
  HTTPS connections and identical vision lookups are reused in memory.
- **Group calls**: it joins when a call starts or rings in one of its groups, and starts one on
  request ("call this group"). It hears who's speaking, stays quiet through chatter not meant
  for it, and speaks when addressed. When everyone else leaves, it leaves too.
- **Talking over each other works**: everything said while it's still thinking joins what it
  answers. Interrupt it and it stops, and remembers how far it got.
- **Tools during calls**: searches, pages, pictures and songs run in the background while it
  keeps talking. Pictures appear on its camera and songs play in the call; both are also sent to
  the chat.
- **Persona on camera**: the active character card's image is the default outgoing picture. With
  no persona, the default bot's profile picture is used. Camera/image tools can replace either.
- **Your camera**: with your camera on, it notices when the picture changes and can talk about
  what it sees. In a group call it watches the latest speaker.
- **Afterwards** the call joins that chat's in-memory conversation for follow-up in text.
  A delegated call keeps the assignment and the recipient's side in their DM session.

### Private questions and delegated messages

- Each group has only its own history. In a DM, ask “Which groups do we share?”,
  “When did we agree to meet in Hiking?” or “What did I say in our groups yesterday?”
  The shortcuts `groups` and `group Exact group name | When are we meeting?` work
  without relying on the model to select a tool. Natural lookups require a new
  request in the latest DM. Each group is read independently; the DM's active
  character uses the findings to write one conversational reply. Only the literal
  `groups` shortcut returns a directory directly.
  The daemon must verify both current memberships before retrieval and again before
  sending. The later of the two join revisions is the starting point. Ambiguous names,
  missing proof, messages without verified revisions or original-text boundaries, and
  sources from before a rejoin are excluded. This includes older archives and local
  outgoing records. Crawly builds a temporary index from eligible originals alone,
  without inherited summaries, names, inferred links, reactions, tools or other histories.
  A shared read can use the sender's caption and photo/video counts, including
  captionless posts, but not private vision notes. A gap in coverage doesn't
  mean nobody posted. The private answer stays out of DM history and tool results.
- In a group: `@Clanker text @Petr: Are you coming?` Use actual Signal mentions.
  Petr can swipe-reply to the delivered DM. Only text directly quoting that message
  is eligible for one report to the originating group after ten seconds of quiet.
  Only the first batch counts: successive replies must be less than ten seconds apart
  both on Signal and when processed. Ordinary DMs, quoted bodies, attachments and
  subsequent replies aren't forwarded.
  The recipient keeps their own side in DM memory. Pending relays don't survive a restart.
- The recipient must be a current member. Typed names, address books, past tags and
  mentions embedded in a quote cannot authorize a delegation. The live checks require
  this repository's signal-cli fork and a V2 group. Delegated texts and calls use
  the group's supplied character card and model selection at request time, without
  either conversation's history or tools. Removing that card invalidates the assignment.
  Use a supplied card or plain mode: a generated mimic card can carry group history.

### Calls on request

"Call me in 10 minutes", "wake me up at 7 with a motivational speech", "call this group in an
hour", "@Clanker call @Petr at 9 pm and remind him to press the button".

- It calls the requester in a DM or group, the whole group or one Signal-tagged member in a group request.
  For “call me” in a group, tag the bot. Your Signal sender ID identifies you.
  Omit the time to call now. A delegated call uses the current request and the call itself,
  without the recipient's earlier conversations or the group's history.
- One planned call per target per originating chat: asking again replaces it, "stop calling" cancels
  it, even while it's ringing.
- An unanswered call is tried once more, then the chat is told.
- The recipient is told about the report. An isolated model selects exact excerpts of
  their speech intended for the group. A separate writer receives the assignment and
  those excerpts. Rust checks the excerpts against the transcript and rechecks access;
  interpreting someone's intent still depends on the model. Incomplete recognition
  or a rejected selection gives a connection status instead.
- Times are local (`LOCAL_UTC_OFFSET`). Planned calls live in memory, so a restart drops them.

### Personas

Upload Tavern character cards (V1, V2, V3) per chat and Crawly speaks as one of them in
everything it writes and says: replies, stay mode, summaries, searches, fact-checks, voice and
calls. Lorebooks, macros and prompt order follow SillyTavern. Each group and each DM has its own
list, and the picked persona survives restarts. Earlier characters' replies remain
attributed history, separate from the current character's examples and instructions.

**Adding a card:** send the card's PNG, tagging the bot in groups. Signal recompresses pictures
and strips the card data, so send it as a file: on desktop rename it to end in `.card`; on a
phone attach it with 📎 → File. A card's `.json` works too. Uploading saves the card without
activating it unless the caption also selects it. Switching, turning off or restoring the default
never removes a saved card. Use numbers for cards named `Off` or `Default`.

### Group helpers

- **Summaries** use surviving group messages since the last `forget`. Scheduled
  digests cover the preceding daily, weekly or monthly interval ending at 09:00 UTC
  (`SCHEDULE`). Manual reads have a separate delivery checkpoint. With `SIGNAL_HISTORY`
  enabled, both read the sealed archive across restarts. Long windows use source
  selection, with original messages reopened for the final summary.
- **Fact-checks**: reply to a message with `@bot is this true?` and it checks every claim in the
  thread, with a web search when it helps.
- **Per-chat model**: `models` lists what your Open WebUI offers, `use <model>` switches the
  chat to it; the default list stays behind it as fallback.
- **Fallback across providers**: give `OLLAMA_MODEL` several models (say, one on your own
  machine and a hosted one) and the bot moves to the next whenever one is offline or fails.

## Commands

Everything above also works by just asking. These are shortcuts. In groups, tag the bot
(`@bot …`); in DMs, type them directly.

| Command | What it does |
|---|---|
| `help` | Commands, current model and persona |
| `summarize` | Summarize arrivals since the last delivered manual summary |
| `search <query>` | Search the web and answer from the results |
| `imagine <prompt>` | An image from exactly this prompt |
| `models` / `use <model>` | List models / switch this chat's model |
| `voices` / `voice <name>` | List voices / pick one for this chat or persona (`voice auto` lets the persona choose) |
| `stay` / `shut` | Join / leave ordinary group conversation. Neither changes retention. |
| `forget` | Clear the working context and hide earlier messages. Explicit replies can restore the quoted ancestry, not siblings (also `reset`, `/reset`, `new chat`). |
| Reply + `is this true?` | Fact-check the replied-to thread |
| `list characters` | This chat's character cards, numbered (0 = no persona) |
| `persona <n>` / `persona` | Speak as character *n* (number or name) / show the current one |
| `persona off` / `persona 0` | Plain bot in this chat, even with an operator default |
| `persona default` | Follow the operator default again (plain if unset) |
| `remove character <n>` | Delete a character card |
| `export character <n>` | The card as a PNG and as JSON, to import in SillyTavern, CharaVault and the like |
| `mimic me` / `mimic @someone` | Create, save and immediately activate a persona based on that person’s writing in this chat |

## Privacy and security

Built for small groups of friends who don't want their chats anywhere they didn't choose.

- **Zero data retention.** By default chat completions request
  `"provider": {"zdr": true, "data_collection": "deny"}`. Use a gateway and providers
  that enforce it for cloud requests. Speech requests also request ZDR.
  `REQUIRE_ZDR=false` is for trusted local backends that reject unknown fields.
- **Participant identity.** DMs use the Signal account UUID (ACI). Older number-keyed
  history is reused only when the retained inbound authors establish one unambiguous
  account. Display labels come from Signal profiles, not local address-book names.
  Equal names never merge accounts. A name, style, mention or quoted statement doesn't
  establish a participant's identity, role or agreement.
- **Signal history is opt-in.** By default the archive disappears on restart. With
  `SIGNAL_HISTORY=true`, the bot keeps a separate authenticated, encrypted record for each
  retained message under `BOT_STORE_PATH` with the extension replaced by `.history`.
  The state key and Signal account must stay stable. No prior history can be downloaded.
  No Open WebUI chat is created. Eligible indefinite records can include separately
  sealed claim pointers, types and dates. Drafts, call transcripts, dependent DM replies,
  working summaries, vectors, inferred aliases and planned calls stay in memory.
  The local index is rebuilt on restart, without sending the archive to a model.
- **Signal controls retention.** Zero timer means no age limit. For disappearing messages
  the bot uses the message timestamp plus its timer, conservatively earlier than read-based
  expiration. Changes apply to new messages; outgoing replies inherit the observed timer.
  View-once messages are excluded. Received deletes for everyone remove the record; another
  device's local-only deletion is invisible. The event loop removes expired files when
  it next runs and checks again on startup. `forget` is a retrieval boundary, not erasure.
- **Trust boundary.** Signal-cli decrypts on the host. The bot, Open WebUI and selected
  provider process plaintext during use. The host can access keys, routing metadata and
  working memory. File counts, sizes and times are visible. Keep the history directory
  out of snapshots and backups: removing a file cannot erase copies elsewhere.
- **Files and settings.**
  - Received files are encrypted as they arrive, with a key that exists only in signal-cli's
    memory. They are deleted after use, and unreadable after a restart.
  - Generated images are kept in memory and deleted from Open WebUI right after download.
  - With Docker, attachments, avatars, sticker packs and call sockets are tmpfs volumes, and
    both containers have read-only root filesystems. With the systemd unit, those downloads
    are symlinks into the runtime directory. They are fetched again after a restart.
  - signal-cli runs with `--disable-send-log`, so sent messages aren't kept in its database.
    Docker logs are capped at 1 MB. Memory can still reach disk through swap: use zram or
    encrypted swap, or none.
  - Settings and character cards are encrypted (XChaCha20-Poly1305, key from `BOT_STATE_KEY`),
    with file names that reveal nothing.
- **Repetition and recall.** Inferred matches favor passages that add new phrases.
  Exact Signal reply paths and the archive remain available. Ordinary text drafts
  with substantial overlap, or in ongoing quoted exchanges, can get one extra
  tool-free model check against the incoming speaker and up to four delivered answers. A failed check
  leaves the original answer intact. This does not change when the bot responds.
  In groups, the prompt distinguishes ordinary stay traffic from direct requests.
  Identical delivered replies are shown once per context window with references
  for subsequent occurrences. Card instructions, lore and examples are separate.
  Replay synthetic group prompts locally with `cargo test --bin signal-bot-crawly
  replay::synthetic_group -- --ignored --nocapture` (Ollama, `dolphin3:latest`).
- **Personas from chat** (`MIMIC=everyone` by default): anyone can use `mimic me` or
  `mimic @someone` with a Signal mention. Success immediately switches this chat to the generated card. No separate `persona` command is needed. A failed request leaves the previous selection unchanged. Only this chat's visible messages are used,
  with a minimum of **15 distinct messages** and up to 300 from that person.
  At `14/15`, one more distinct message is needed. Text and authored captions
  count; quotes from others, bare tags, reactions and media descriptions don't.
  `forget` hides the old messages. An explicit Signal reply can bring back
  that branch's surviving ancestors, never the rest of the chat. You can
  swipe on the original and send `mimic me` as the reply. The command itself
  doesn't count as a writing sample.
  Crawly samples across the visible history, including recent corrections
  and different reply partners. It measures writing habits locally and asks
  the chat's model for original example exchanges and optional topical lore.
  [How the card builder selects and checks evidence](MEMORY.md#building-a-writing-voice).
  With `self`, people can only make a persona of themselves; with `admins`, explicitly
  listed owners can also make one of anyone in the chat. Every mode uses this chat alone.
  A generated card depends on its samples and their quoted parents. It is retired if
  support changes, expires, is deleted or becomes hidden by `forget`. On restart the
  sources must still be available. Older generated cards without provenance are removed
  from selection but kept sealed. If cards share a name, select by number.
  A previously exported file can't be recalled.
- **No identifiers to models.** Phone numbers and UUIDs are replaced by display names, and any
  phone number left in a prompt is redacted. Logs never contain message content, prompts,
  numbers or group names.
- **Calls hide your IP**: media is relayed through Signal's servers, so no participant learns
  the server's address. Group calls verify Signal's call server against Signal's own root
  certificate.
- **Tool boundaries.** Anything the model reads can carry instructions, so:
  - pages open only from links in the conversation or in search results;
  - the model's graph tool can only read the current chat;
  - the profile picture tool follows `BOT_ADMINS` and is disabled in memory portrait mode;
  - searches and images are capped per answer.

  MCP servers receive whatever the model writes, which can include message content, so only
  add servers you trust with that.
- **Who can reach it**: `DM_ALLOW` limits who gets answers in DMs and who it calls.

**What's still on you:**
- **The disk.** Signal's encryption ends at the device that runs the bot. signal-cli's account
  data (keys, contacts and groups) and the bot's state belong on an
  encrypted volume whose key isn't stored on the same disk, for example LUKS unlocked over SSH
  after boot. Whoever controls the running host can still read its memory.
- **The signal-cli socket is unauthenticated.** Keep it a unix socket or on the compose
  network; never publish the port.
- **Outbound traffic.** Sites Crawly reads see the server's IP; send its traffic through a VPN
  if that matters.
- **Your providers.** What a hosted model or API does with a request beyond its own
  zero-retention promise is between you and them. Pick ones you trust, or run models locally.

## Setup

### What you need

- **A phone number for the bot.** Register a Signal account with it on a phone. The bot runs as
  a linked device of that account.
- **Open WebUI** with API keys enabled (`ENABLE_API_KEYS=True`), connected to at least one chat
  model. Give the bot its own Open WebUI user and an API key (*Settings → Account → API Keys*).
  For search, enable Open WebUI's web search with any engine it supports. For a self-hosted
  engine (e.g. SearXNG), also set `BYPASS_WEB_SEARCH_EMBEDDING_AND_RETRIEVAL=true` so searches
  aren't stored in its vector database.
- **Optional, for more abilities:**
  - an OpenAI-compatible image API (otherwise Open WebUI's image engine is used);
  - an OpenAI-compatible audio API for voice and calls;
  - a song endpoint;
  - a vision and an audio model in Open WebUI;
  - MCP servers.
- **To build:** Rust, plus (for calls) the forks in `vendor/`. Docker does all of it for you;
  the signal-cli native build needs about 8 GB of RAM.

Clone with the submodules:

```bash
git clone --recursive https://github.com/hajekad/signal-bot-crawly.git
cd signal-bot-crawly
```

### Docker Compose

1. **Link the Signal account** (before the daemon starts; a running daemon holds the account):

   ```bash
   echo "SIGNAL_PHONE_NUMBER=+1234567890" > .env
   docker compose build
   docker compose run --rm signal-cli link -n signal-bot
   ```

   Turn the printed `sgnl://linkdevice?...` link into a QR code (`qrencode -t UTF8 'sgnl://...'`)
   and scan it on the bot's phone: *Signal → Settings → Linked devices → +*.
2. **Configure** the `signal-bot` service in `docker-compose.yml`: at least `OPEN_WEBUI_URL`,
   `OPEN_WEBUI_API_KEY`, `OLLAMA_MODEL` (the default chat model's id) and `BOT_STATE_KEY`
   (`openssl rand -hex 32`). Add keys for the optional parts (see Configuration).
3. **Start:** `docker compose up -d`.
4. **Add the bot's number to your groups.** It finds every group it's in by itself.

### Without Docker

Build signal-cli and the call tunnel from `vendor/`, and the bot:

```bash
# signal-cli (GraalVM native image; ./gradlew installDist for a JVM build)
(cd vendor/signal-cli && ./gradlew nativeCompile && cp build/native/nativeCompile/signal-cli ~/.local/bin/)
# call tunnel (needs Rust, cmake, protobuf-compiler, clang, libpulse-dev)
(cd vendor/signal-call-tunnel && ./build.sh && cp signal-call-tunnel/target/release/signal-call-tunnel ~/.local/bin/)
cargo build --release && cp target/release/signal-bot-crawly ~/.local/bin/
```

Link the account with `signal-cli -a +1234567890 link -n signal-bot` (QR code as above). Then
run the daemon in manual receive mode, so messages wait on Signal's servers while the bot is
down:

```bash
SIGNAL_CALL_TUNNEL_AUDIO_MODE=pipe SIGNAL_CALL_TUNNEL_SOCKET_DIR="$XDG_RUNTIME_DIR/signal-calls" \
signal-cli -a +1234567890 daemon --socket "$XDG_RUNTIME_DIR/signal-cli/socket" --receive-mode=manual --no-receive-stdout
```

`deploy/` has systemd user units for both: copy `deploy/env.example` to
`~/.config/signal-bot-crawly/env` (mode 600) and fill it in, and the two `.service` files to
`~/.config/systemd/user/`.

## Configuration

Everything is set through environment variables. Both channels require `OPEN_WEBUI_API_KEY`.

### Telegram (text only)

Create a bot with [BotFather](https://t.me/BotFather). Run a separate Crawly process
using the Rust binary, **not** the Signal Compose stack. Supply `TELEGRAM_BOT_TOKEN`
as a secret environment variable and use a separate Open WebUI bot account. No Signal
number, daemon or public webhook is needed. Stop any other poller and remove any existing
webhook for this bot first. For example, with both secrets already exported:

```sh
BOT_CHANNEL=telegram DM_ALLOW=tg:123456 TELEGRAM_GROUPS=tg:-1001234567890 cargo run --release
```

Replace the examples with actual numeric IDs. Omit either list to disable those chats.
Start a DM with the bot or mention `@YourBotUsername` in an allowed group. Replies to
the bot also invite it to respond. Group privacy mode limits which messages Telegram
forwards; turn it off via BotFather and re-add the bot only if members agree to full
conversation access for stay mode or summaries. **Bot chats are not end-to-end encrypted.**
Model-side zero-retention settings do not govern Telegram's servers. Telegram does not
notify bots about ordinary deletions. Use Crawly's `forget` command to clear its chat memory.

Text, replies and edits to recently seen messages work in DMs and ordinary groups.
Forum topics, media, calls, reactions, cross-chat relay and membership-based lookups are
not supported. Output is plain text. The reply address cache is in memory only; after a
restart an old message can be answered without a native quote. Settings, cards and optional
history live in `telegram-<bot-id>/` next to the configured state file, separate from Signal.

| Variable | Default | Description |
|---|---|---|
| `BOT_CHANNEL` | `signal` | Select `signal` or `telegram` for this process |
| `TELEGRAM_BOT_TOKEN` | unset | Required for Telegram; never publish this token |
| `TELEGRAM_GROUPS` | none | Comma-separated allowed groups, e.g. `tg:-1001234567890` |
| `TELEGRAM_HISTORY` | `false` | Persist encrypted Telegram history. Requires a separate `BOT_STATE_KEY` of at least 32 bytes. Independent of `SIGNAL_HISTORY`. |


**Basics**

| Variable | Default | Description |
|---|---|---|
| `SIGNAL_PHONE_NUMBER` | *required for Signal* | The bot's Signal number |
| `OPEN_WEBUI_API_KEY` | *required* | The bot user's Open WebUI API key |
| `OPEN_WEBUI_URL` | `http://open-webui:8080` | Open WebUI, on localhost or a private network (plain HTTP) |
| `OLLAMA_MODEL` | | Chat models in priority order, comma separated (`own-box-model, hosted-model`): the first that answers wins, and when one is offline or fails the next takes over. One that just failed is skipped for a minute. A chat's `use <model>` goes first, the list after it; `use default` resets that |
| `CONNECTIONS` | | Named hosts with their models, `Home PC=local-model;Cloud=model-a,model-b,model-c`. Chats pick one with `connection <n>` and its models with `use a`, `use b`, ...; a picked connection is the only one used, and it stays picked |
| `CALL_TRACE` | off | Call timing, audio levels, queue and playback diagnostics. No speech, replies or participant names. Disabled for delegated calls. |
| `CALL_MODEL` | the chat's | Models for calls instead, same format: e.g. without a slow thinking model, since calls need the first words fast |
| `BOT_STATE_KEY` | the API key | Encrypts settings and cards. Set it, so rotating the API key doesn't lock you out |
| `SIGNAL_HISTORY` | `false` | Persist encrypted Signal messages across restarts. Requires a separate random `BOT_STATE_KEY` of at least 32 bytes. |
| `MIMIC` | `everyone` | Anyone can make a persona of anyone in the current chat. Also accepts `self`, `admins` or `off`. |
| `MEMORY_MAP_DIR` | off | Auto-update the Signal avatar and write `avatar.jpg` and `memory.html` here (private tmpfs recommended, requires ffmpeg). |
| `MEMORY_MODEL_DIR` | off | Read-only directory with the [pinned MiniLM weights and tokenizer](MEMORY.md#local-multilingual-memory). Enables in-process semantic indexing and provisional interaction patterns. |
| `BOT_STORE_PATH` | `~/.config/signal-bot-crawly/state.enc` | Encrypted settings; cards go in `cards/` next to it |
| `CRAWLY_COMPACT_PROMPT` | off | Set `1` for shorter group-chat instructions and focus labels on local models. Limits recent history to 12 records / 1,600 UTF-8 bytes, graph preview to 1,200 bytes plus paging hints, and inferred evidence to 480 bytes. Prioritizes the quoted parent; older evidence remains available via `read_reply_graph`. Uses source extracts instead of model-generated index hints during group compaction. These are history budgets, not a total token cap. Keeps current messages, card definitions and tool schemas. DMs are unchanged. |
| `CRAWLY_DEFAULT_CARD` | unset | Local PNG or JSON character card for text chats without a selected persona. `persona default` restores it; `persona 0` disables it for that chat. The file is not added to chat exports. |
| `BOT_NAME` | its Signal profile name | Only for a profile without a name |
| `DM_ALLOW` | Signal: `*`; Telegram: none | Comma-separated Signal numbers or UUIDs, or Telegram users like `tg:123456`. Explicit `*` allows anyone. |
| `BOT_ADMINS` | Signal: `*`; Telegram: none | Everyone may change the manual profile picture. Set a list of numbers or UUIDs for owner DMs only, or an empty value to disable manual changes. |
| `REQUIRE_ZDR` | `true` | Send the zero-data-retention routing field; `false` for backends that reject it |

**Signal**

| Variable | Default | Description |
|---|---|---|
| `SIGNAL_CLI_SOCKET` | `$XDG_RUNTIME_DIR/signal-cli/socket` | signal-cli daemon socket |
| `SIGNAL_CLI_TCP` | | signal-cli daemon `host:port` instead of the socket |
| `SIGNAL_CLI_ATTACHMENTS` | `~/.local/share/signal-cli/attachments` | Where received files are deleted after use |
| `BOT_UUID` | asked from signal-cli | The bot account's UUID |
| `READ_RECEIPTS` | `true` | Send read receipts for messages it answers |

**Seeing, hearing and making**

| Variable | Default | Description |
|---|---|---|
| `IMAGE_API_URL` / `IMAGE_API_KEY` | Open WebUI's engine | OpenAI-compatible image API (needed for model choice and negative prompts) |
| `IMAGE_MODEL` / `IMAGE_MODELS` | `z-image-turbo` / all | Default image model / comma-separated models the bot may pick and fall back to |
| `VISION_MODEL` | `moonshotai/kimi-k3.1-pro` | Model (in Open WebUI) that looks at pictures, video previews, stickers and camera frames; `none` = off |
| `AUDIO_MODEL` | `xiaomi/mimo-v2.6-pro` | Model (in Open WebUI) that listens to voice messages and music; `none` = off |
| `SONG_API_URL` / `SONG_API_KEY` | off | Music endpoint: `POST {"model", "input"}` with a bearer key |
| `SONG_MODELS` | `google/lyria-3-pro` | Music models in order; later ones are fallbacks |

**Voice and calls**

| Variable | Default | Description |
|---|---|---|
| `SPEECH_API_URL` / `SPEECH_API_KEY` | off | OpenAI-compatible audio API that serves the voice catalog's models. Turns on voice replies and calls |
| `STT_MODEL` | `mistralai/voxtral-mini-transcribe-3-0` | Speech recognition model. On OpenRouter HTTP 402, retries the clip using `AUDIO_MODEL` with ZDR on the same endpoint and retries primary STT after one minute. `AUDIO_MODEL=none` disables this fallback. |
| `TTS_VOICE` | `jessica` | Default voice (a name from `voices`) |
| `CALLS` | on with speech | `false` stops it from answering or making calls |
| `LOCAL_UTC_OFFSET` / `LOCAL_EU_DST` | `1` / `true` | Local time for planned calls: hours from UTC, EU summer time |

**Tools**

| Variable | Default | Description |
|---|---|---|
| `MCP_CONFIG` | `~/.config/signal-bot-crawly/mcp.json` | Extra MCP servers, standard `mcpServers` JSON |

MCP servers come from two places, refreshed every few minutes:

- **Open WebUI:** *Admin Settings → External Tools* (type MCP, Streamable HTTP, bearer key or
  none). Its tool filter limits which tools the bot gets; servers that need an OAuth sign-in
  are skipped.
- **`mcp.json`:** for servers Open WebUI can't run, such as local commands. Use the standard
  format MCP READMEs give; `${VAR}` is read from the bot's environment, so keys stay out of the
  file:

  ```json
  {"mcpServers": {
    "files":  {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/srv/share"]},
    "remote": {"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer ${REMOTE_MCP_KEY}"}}
  }}
  ```

Skills from Open WebUI's *Workspace → Skills* are offered to the model by name and description;
it loads one when a task calls for it.

**Prompts** (built-in defaults; `{bot_name}` is filled in): `DM_PROMPT`, `SUMMARY_PROMPT`,
`SCHEDULED_SUMMARY_PROMPT`, `SEARCH_PROMPT`, `FACT_CHECK_PROMPT`. Summaries: `SCHEDULE`
(`daily`, `weekly` default, `monthly`), `GROUP_REFRESH_INTERVAL` (seconds, `300`).

## Upgrading

Pull with `git pull && git submodule update --init --recursive`, rebuild, restart signal-cli,
then the bot.

- **Renamed settings:** `SPEECH_API_URL`/`SPEECH_API_KEY` and `SONG_API_URL`/`SONG_API_KEY`
  replace the provider-specific names. The old names still work.
- **Older versions left things on disk.** At startup the bot removes what it can find: old
  received files, Open WebUI chats it created (`DM-…`, `Stay-…`), and generated images in its
  Open WebUI account. Once, by hand, with the bot and signal-cli stopped:
  1. Move signal-cli's data directory and the bot's state to an encrypted volume (see Privacy).
  2. Delete signal-cli's old download folders. With Docker, the memory-only volumes hide them
     but don't remove them: `rm -rf signal-cli-config/attachments signal-cli-config/avatars
     signal-cli-config/stickers` with the containers stopped. The systemd unit replaces them
     itself on first start.
  3. Overwrite the free space of every disk that held them:
     `dd if=/dev/zero of=<mount>/wipe bs=4M; rm <mount>/wipe; sync`, plus `fstrim <mount>` on
     SSDs. Delete filesystem snapshots and VPS backups from that time too.
  4. In Open WebUI's data directory, empty `cache/image/generations/` and reset the vector
     storage (*Admin → Documents*).
  5. Versions before December 2026 logged phone numbers in errors. Clear the logs:
     `journalctl --rotate && journalctl --vacuum-time=1s`, or recreate the containers.
- **From signal-cli-rest-api:** the bot now talks to a signal-cli daemon. Set
  `SIGNAL_CLI_SOCKET` or `SIGNAL_CLI_TCP` (`SIGNAL_API_URL` and `POLL_INTERVAL` are gone), and
  link again or reuse the old data directory.

## Development

```bash
cargo test --bin signal-bot-crawly    # unit tests, no services needed
cargo test --locked --test characters # character creation and chat, loopback only
cargo test --test integration         # needs a local Ollama
cargo clippy
cargo build --release                 # ~3 MB binary
```

The [character regression suite](tests/fixtures/characters/README.md) runs the real bot
against synthetic conversations and scripted model replies. Add a `*.voice.json`
fixture to check another writing style from source messages through card export
and prompt assembly. No Signal account, private card or model download is needed.

The bot is one blocking event loop with no async runtime and a few standard crates (serde,
RustCrypto, regex, base64, ureq with rustls). signal-cli pushes messages over JSON-RPC; calls
run through the call tunnel, which signal-cli starts per call. `CLAUDE.md` maps the modules.

The forks in `vendor/` are git submodules:
- **signal-cli** (branch `crawly-calls`): group calls, video, live-encrypted attachments,
  on-demand avatars and stickers, no identifiers in logs.
- **signal-call-tunnel** (branch `crawly-video`): call audio and video over sockets, relay-only
  media, group calls on Signal's call server.

## License

The bot is under the [Mozilla Public License 2.0](LICENSE). The forks in `vendor/` keep their
own licenses: signal-cli is GPL-3.0, signal-call-tunnel and RingRTC are AGPL-3.0. They run as
separate programs the bot talks to over sockets.
