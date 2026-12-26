# Channels: other messaging services

Plan for running Crawly on services other than Signal: Telegram, Discord and WhatsApp.
Status: Phase 0 merged (#16); Telegram Bot API text transport implemented, live DM and group replies confirmed, restart verification pending. Discord and WhatsApp not started.

See the [product roadmap](roadmap.md) for priorities and release criteria. The dedicated Telegram user account is [on hold](#telegram-terms).

## Starting point before Phase 0

Crawly is Signal-shaped throughout, not only at a connector boundary.

Already service-neutral (about half the code): the model and tool side (`agent.rs`,
`webui.rs`, `mcp.rs`, `web.rs`), personas (`tavern.rs`, most of `cards.rs` and `mimic.rs`),
`crypto.rs`, `store.rs`, `scheduler.rs`, and the speech code in `voice.rs` and `audio.rs`.
signal-cli runs as a separate program over a socket, a pattern other services can reuse.

Signal-specific:

1. **No connector interface.** `signal.rs` is 51 free functions over one shared connection,
   with no trait or handle. `main.rs` calls them 169 times, `call.rs` 36, `agent.rs` 31,
   `relay.rs` 18.
2. **The core message type is Signal's.** The graph, saved history, conversation state,
   cards, mimic and relay all take `signal::Message`, `Quote`, `Mention`, `Attachment` and
   `Reaction`.
3. **Messages are identified Signal's way**, by timestamp plus author, because that is how
   Signal quotes. The graph indexes by timestamp. Telegram and Discord use message IDs.
4. **Chat IDs follow Signal conventions.** A DM is keyed by number or UUID, a group by its
   base64 ID, and some code tells them apart by guessing (`contains('=')`, `is_aci`).
5. **Signal-only features run through the core:** group membership revisions (the relay and
   mimic privacy windows), disappearing timers (saved history), mention placeholders
   (`U+FFFC`), sticker packs, and Signal text-style formatting.
6. **Calls** (`call.rs`) are built on the Signal call tunnel. Its interface is audio in and
   out over a socket, a reasonable seam later; for now calls stay Signal-only.

## Phase 0: a channel interface, Signal only

No change in behaviour. This is most of the work.

- **Shared types** in `channel.rs`:
  - chat and person IDs that carry the service;
  - a message reference: chat, ID and author (Signal's ID is `timestamp:author`);
  - replies as a message reference;
  - mentions as positioned spans instead of placeholders;
  - attachments as handles the service fetches;
  - capabilities: reactions, quotes, typing, read receipts, voice notes, stickers,
    disappearing timers, membership history, calls.
- **A `Channel` trait**: event stream, send, reply, react, typing, attachment fetch and
  delete, membership, profile, avatar. Signal is the first implementation, wrapping
  today's `signal.rs`.
- **The graph indexes messages by ID** instead of by timestamp.
- **Saved data stays where it is.** Signal IDs stay unprefixed, so settings, cards and
  history need no migration. Other services get prefixed IDs (`tg:`, `dc:`, `wa:`), and so
  do their `DM_ALLOW` and `BOT_ADMINS` entries.
- **Features needing Signal-only abilities switch off safely.** The relay and cross-chat
  mimic need proof of when someone was in a group; where a service can't give it, they stay
  off.
- **Formatting** moves into each service's code.
- **Handlers move out of the event loop** into a dispatcher that receives the channel.
- **A shared test suite** every service must pass: a fake channel plus fabricated fixtures
  per service (no identifiers copied from live output).

One process per service at first, picked by a setting. Each service keeps its own secrets
and failures, and nothing crosses between services by accident. A single process serving
several services can come later, if cross-service features are wanted.

### What Phase 0 delivered

- `src/channel.rs`: the shared message types (moved out of `signal.rs`), `Capabilities`,
  inbound events (`Inbound`, `TypingEvent`), `SharedGroup`, and the `Channel` trait:
  receiving, chats and people, sending, media, delivery state, account-id checks.
  `channel::install` picks the service at startup and `channel::active()` returns it.
- `signal::Signal` implements the trait over the existing functions. Every core module
  (agent, relay, graph, conversation, cards, mimic, memory, the main loop) sends, receives
  and checks ids through `channel::active()`. No behaviour change; all tests pass.
- Calls start only when the service reports the `calls` capability.
- Trait defaults are the safe choice for a new service: no membership proof, no profile
  data, unknown id formats are not verified accounts. The relay and cross-chat mimic
  therefore stay off until a service proves membership.

Changed from the plan above:

- **Message identity stays a millisecond timestamp plus the author**, instead of the graph
  indexing by message ID. Each service maps its message ids onto that: Discord ids carry a
  millisecond timestamp; Telegram can use `date * 1000 + message_id % 1000`. The service
  keeps an in-memory map back to its own ids for replies and reactions. This leaves the
  graph and saved history untouched.
- **Mentions stay placeholders** (`U+FFFC` in the text, one entry per placeholder in
  `mentions`). A service converts its mention spans into that form.
- **Handlers were not moved out of `main.rs`.** They now talk only to the channel, which is
  enough for a second service; splitting them can wait.

Still Signal-only, by design: `call.rs` (calls), Signal's startup (`start_signal` in
`main.rs`), its envelope parsing (including `retention::change`), and the cleanup of labels
in archives from older Signal versions. A new service adds a `start_*` function, a module
implementing `Channel`, and a setting choosing it (the settings check makes sure that
setting is documented).

## Phase 1: Telegram

**1a: text transport.** `BOT_CHANNEL=telegram` opts one process into the Bot API.
See [setup and privacy](../README.md#telegram-text-only). The bot uses explicit group
and DM allowlists and per-bot storage. Text updates, edits, UTF-16 bot mentions,
long polling, native styled text and native replies use the shared channel interface.
The last 4096 message addresses are cached in memory, scoped by chat and author.
There is no general Telegram deletion event. Membership-dependent features stay off.

**Next:** finish DM and group tests, including denied chats, privacy mode, reply
threading, edits and restart. Add retry/backoff for Telegram rate limits and test
recovery. Defer file transfer and voice notes. Forum topics need separate chat keys before support.


- **No new crates:** the Bot API over HTTPS with long polling, through the existing `ureq`.
- **Mapping:** message IDs and replies map directly; mentions arrive as positioned spans
  (UTF-16 offsets, as the text-style code already uses); voice notes are OGG/Opus, which
  ffmpeg handles.
- **Constraints:**
  - In groups, bots only see commands, mentions and replies until privacy mode is off, so
    stay mode needs it off.
  - No disappearing timer: saved history follows the history setting only.
  - Bots can't make calls.
- **Privacy:** chats with bots are not end-to-end encrypted. The README's promise has to say
  Telegram's servers see everything.

### Telegram terms

The dedicated-account experiment is paused. Only the opt-in BotFather Bot API
transport is in scope. Using a bot does not exempt AI use from Telegram's terms.

**Policy boundary:** [Telegram API terms §1.5](https://core.telegram.org/api/terms)
and [content licensing terms](https://telegram.org/tos/content-licensing) restrict
AI use of Telegram data, including deployment and benchmarking. Exceptions may
be granted under specified ongoing individual consent conditions; a private
chat alone does not establish one. Verify permission before any AI use, including
Bot API testing.

## Phase 2: Discord

Medium.

- **New dependency:** receiving messages needs the Gateway WebSocket, so a WebSocket client
  (`tungstenite` over the existing rustls fits the crate rule). Also the Message Content
  privileged intent, heartbeats, resume and rate-limit handling.
- **Mapping:** message IDs, replies, `<@id>` mentions and reactions map cleanly; markdown is
  native; attachments come from Discord's file servers.
- **Privacy:** text is not end-to-end encrypted.
- **Voice is a separate, large project.** Discord voice is end-to-end encrypted with DAVE,
  and apps without DAVE support can't join calls.

## Phase 3: WhatsApp

Needs a choice of route first.

- **A. Meta's official Cloud API.** It has a Groups API, but a business can't add people,
  only send invite links, so the bot can't join existing friend groups. It also needs a
  business number and Meta verification, a public HTTPS webhook (a new way into the server
  that the bot doesn't have today), and templates outside the 24-hour reply window. A poor
  fit for friend groups.
- **B. A linked-device bridge on whatsmeow (Go)**, run as a separate program like
  signal-cli. It joins existing groups and keeps end-to-end encryption up to the server. It
  is unofficial, WhatsApp can ban the number, and the Docker image needs Go. Only on a spare
  number, if at all.

## Open decisions

1. WhatsApp: route A, route B on a spare number, or skip it.
2. The same person on several services: separate people (proposed), or admin-declared links
   that mimic and the relay could use.
3. Telegram requires explicit opt-in. Apply the same rule to Discord?


## Sources

- [WhatsApp Groups API](https://developers.facebook.com/documentation/business-messaging/whatsapp/groups/)
- [WhatsApp group messaging](https://developers.facebook.com/documentation/business-messaging/whatsapp/groups/groups-messaging/)
- [Discord: every voice and video call is now end-to-end encrypted](https://discord.com/blog/every-voice-and-video-call-on-discord-is-now-end-to-end-encrypted)
- [Discord: bringing DAVE to all platforms](https://discord.com/blog/bringing-dave-to-all-discord-platforms)
