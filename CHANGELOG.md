# Changelog

Still 0.x: the environment variables and the Docker layout can still change; renamed
settings keep their old names working.

## [Unreleased]

### Added
- Personas from chat (`MIMIC=everyone` by default): `mimic me` or `mimic @someone`
  has the chat model write a character card with lore from how that person writes in this
  chat, read from the message graph. Only in `self` and `admins` modes, their own lines from
  other chats (same UUID) sharpen the style: only groups the asker is in, from while they
  were a member, and their DM when they ask for themselves; lore stays from this chat. The
  card joins the chat's characters, so `persona <n>` makes the bot talk like them.
- `export character <n>` sends any character as a card PNG (V3 in `ccv3`, V2 in `chara`) and
  as JSON, for SillyTavern, CharaVault and the like.
- Connections: `CONNECTIONS` names the hosts behind your models. `connection` lists them,
  `connection <n>` picks one for a chat (it stays picked and the bot never moves to another
  host by itself), `connection auto` goes back to the priority list. Models are lettered per
  connection (`use a`), and `use default` resets a chat's model. The help and `connection` say
  which connection and model answered last.
- Nothing signal-cli downloads touches the disk: avatars and sticker packs join attachments
  in memory (tmpfs volumes in Docker, the runtime directory under systemd), signal-cli runs
  with `--disable-send-log`, and both containers have read-only root filesystems. Docker
  logs are capped at 1 MB.
- CI builds the signal-cli image too (set `SUBMODULES_TOKEN` while the forks are private), and
  fails when the code reads a setting the README doesn't list.
- Model lists: `OLLAMA_MODEL` (and `VISION_MODEL`, `AUDIO_MODEL`) take models in priority order;
  when one is offline or fails the next answers, and one that just failed is skipped for a
  minute. A streamed answer only moves on before its first words. `CALL_MODEL` sets the models
  for calls.

### Fixed
- `CALL_MODEL` no longer overrides a chat's picked connection: a pinned host is never left.
- "Last answered by" is per chat's model list and counts streamed answers too; it was shared
  across chats and missed calls.
- `connection <n>` without `CONNECTIONS` says none are configured.
- Stay mode no longer answers bursts that don't address the bot; it keeps them as context for
  when someone does. Being spoken to always produces an answer, including when the model comes
  back empty.
- Calls: an addressed answer is never restarted endlessly after an interruption, and
  `[silent]` is only allowed for other people's group chatter. A
  brief settling window lets a later clarification join the same turn. Speech starts in small
  clauses instead of waiting for the first whole sentence. Silence detection no longer sticks
  on background noise.
- `CALL_TRACE=1` logs the call pipeline each second, including recognised speech and replies for
  debugging. With it off, message content stays out of logs.
- Calls keep the full text and persona actions from all tool rounds, rather than forgetting
  everything but the last round. Identical background jobs already running are not paid for twice.
- The active persona's card image is the call camera's default; the bot profile picture is used
  only with no persona. Explicit camera/image tools override the default.
- Incoming group calls answer recognised speech immediately instead of waiting for a participant
  update; speech itself marks the call as reached. The last other participant leaving ends the
  group call immediately, while an initially empty/unknown participant list does not.
- DM bursts produce one answer to the whole current conversation, not one answer per message.
  New messages before delivery supersede the unsent answer but keep it as a draft to revise with
  the full history and every newer message. Any burst message can be quoted; the newest is default.
- Interrupted replies become an append-only correction in the next turn, preserving provider
  prompt-cache prefixes. Recognition clips omit excess trailing silence and use a proper
  anti-aliasing resampler.
- HTTPS agents and their connection pools are reused; identical image+question vision requests
  use a bounded in-memory cache. Token logs include the model and output count.

## [0.4.0] 2026-12-13

### Added
- Stickers people send are seen like pictures; `view_profile` reads a member's profile
  (name, about, picture; never number or username) or the group's when asked. signal-cli keeps downloading avatars and sticker packs.
- Startup deletes generated images older versions left in Open WebUI (its account's
  `generated-image…` files). The README lists a one-time cleanup of what older versions left
  on disk (free space, Open WebUI caches, logs).
- Voices: 30 zero-data-retention voices, young women first (`voices`, `voice <name>`,
  `voice auto`), one per chat and per persona. A persona without a chosen voice gets one
  picked by the chat model to fit its card. Voice messages use the expressive model, calls
  the fast one.

- Calls: group calls (joins when one rings or starts in its groups), 1:1 video calls, and
  calls on request (`schedule_call`: "call me in 10 minutes", "wake me up at 7", "call @Petr
  at 9 pm", "call this group in an hour"), tried twice.
- Turn-taking for group calls: every utterance is transcribed beside the conversation and
  processed as it arrives, labelled with speaker and time; Crawly stays silent through
  chatter, answers when addressed, folds in what's said while it thinks, and keeps how far it
  got when someone talks over it.
- `vendor/`: Crawly's forks of signal-cli (group calls, attachments encrypted at rest with an
  in-memory key) and signal-call-tunnel (pipe audio, video, group calls), as git submodules;
  the Docker image builds both.

### Changed
- Provider-neutral settings: `SPEECH_API_URL`/`SPEECH_API_KEY` and `SONG_API_URL`/`SONG_API_KEY` (the `OPENROUTER_*` and `CLOUDFLARE_*` names still work). README rewritten for the full scope.
- License: MPL-2.0 (was AGPL-3.0), with the contributors' agreement.
- Calls speak at once: the answer streams from the model and each sentence goes to speech
  synthesis as soon as it's written; the opening is made while the call rings and plays the
  moment it's picked up; a persona's voice is picked when the persona is, never holding up a
  call.
- Calls on request: one planned call per person or group (asking again replaces it), tried
  twice, `cancel_call` stops them (also one ringing now), "now" means now, and a call made
  for someone else ends with a short report in the chat that asked.
- The bot's name is the one on its Signal profile (`BOT_NAME` only if that has none); with a
  persona, the persona's name. Being called by name in stay mode and group calls follows it.
- `TTS_VOICE` names a voice from the list (default `jessica`); `TTS_MODEL` is gone.

### Fixed
- Blank (all-black) images from the image service's filter are no longer sent; they're retried once, then on the other image models. JPEGs are sent as JPEG, not labelled PNG.
- Group calls: Crawly leaves the call properly when it hangs up, so the call no longer lingers with a Join button.

## [0.3.0] 2026-12-11

### Added
- Agent tools: web search, `read_page`, art-directed images checked by a vision model,
  Open WebUI skills and any MCP server (`IMAGE_MODELS`, `VISION_MODEL`, `MCP_CONFIG`).
- Audio: voice messages and music are heard (`AUDIO_MODEL`); voice messages get voice
  replies; `generate_song` (`SONG_API_URL`, `SONG_MODELS`).
- Signal calls: 1:1 calls with speech in and out, background tools and the camera
  (`SPEECH_API_URL`, `CALLS`).
- Groups: swipe-replies, emoji reactions, reply chains and quotes reach the model, stable
  aliases for unnamed people, a `reset` command, compaction of long histories.
- Docker: ffmpeg in the bot image; the signal-cli image builds a pipe-mode call tunnel and
  shares its socket directory with the bot on a tmpfs volume.

### Changed
- Stay mode joins in on every new burst, looks at pictures, times out after 6 minutes and
  survives restarts (only the on/off flag is stored).
- Prompt caching: each chat keeps a sticky session id.

### Fixed
- Reply chains, fact-checks and summaries only look up messages in the same chat.
- `read_page` only opens links from the conversation or search results, and only public
  addresses, checked in the resolver it connects with.
- Manual profile changes are open by default; `BOT_ADMINS` can restrict them.

### Dependencies
- ureq and rustls (ring) for HTTPS. Together with the rest, the lockfile grew from 41 to
  115 crates.

### Still cannot
- Video in calls: it needs the `crawly-video` tunnel branch, which isn't public.
- Calls have not been tested end to end with a live Signal call.

## [0.2.0] 2026-12-06

Shipped as PR #8 and the commits before it without a version bump; recorded here after
the fact.

### Added
- Character personas from Tavern cards (V1/V2/V3, `.card` files and card JSON).
- Zero data retention on every LLM request (`REQUIRE_ZDR`).
- `DM_ALLOW`, `READ_RECEIPTS`, `BOT_UUID`, `SIGNAL_CLI_SOCKET`, `SIGNAL_CLI_TCP`.

### Changed
- signal-cli daemon over JSON-RPC (unix socket or TCP) in manual receive mode replaces
  polling signal-cli-rest-api, so messages sent while the bot is down are kept.
- State is encrypted with XChaCha20-Poly1305 under `BOT_STATE_KEY`; old files migrate.
- Phone numbers and UUIDs are kept away from the model.

### Removed
- `SIGNAL_API_URL` and `POLL_INTERVAL`.
- Open WebUI chats for DMs and stay mode; old ones are deleted at startup.

### Dependencies
- serde_json, RustCrypto (chacha20poly1305, hkdf, sha2), regex and base64 replace the
  hand-written parsers and crypto: 41 crates locked, from none.
