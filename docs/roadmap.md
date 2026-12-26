# Crawly roadmap

**Decision (2026-12-25): Crawly is a conversational participant first.** It has a recognizable voice and can listen without speaking. Personal assistance is a separate, bounded capability, not the default purpose of every exchange. A DM can be social; a group message can contain a task for one person.

This is the editable product plan. See [channel implementation notes](channels.md) for transport details and the [README](../README.md) for shipped behavior. The safeguards and release criteria below are targets, not claims about the current implementation.

## Now: finish Telegram

1. **Finish the Bot API text transport ([#17](https://github.com/hajekad/signal-bot-crawly/pull/17)).** Live tests confirmed DM and private group replies, mentions, native replies and `stay`/`shut`. Native formatting and multipart Unicode delivery have offline coverage only. Still verify edits, duplicate updates and restart in a permitted live test. Check that prompts and help describe Telegram, not Signal-only features. Record actual sends, not just model output. Keep Signal as the default. Do not block this work on a personality rewrite.
2. **Make text delivery reliable.** Exercise rate limits, reconnects and interrupted sends. Recover without duplicate delivery or replying to old traffic at startup. Document what happens to native reply links after restart. Provide a reproducible standalone deployment and rollback before widening the pilot.
3. **Dedicated Telegram account: paused.** The baseline is BotFather only. Review [Telegram terms](channels.md#telegram-terms) before any AI use, including Bot API testing. Keep #18 and conversational tuning separate from #17.

Defer broader media work until the text pilot informs what can be shared. Discord and WhatsApp follow their own supported account models; don't assume Signal-style account automation is portable. Keep Open WebUI in place. Optional inference providers are a later, independent change.

## Next: Discord, then WhatsApp

Follow the [channel plan](channels.md#phase-2-discord). Deliver Discord group and direct text support first, then WhatsApp through a supported integration. Verify delivery, addressing, privacy boundaries and recovery on each platform before moving on to participation styles.

## After channel expansion: `stay <approach>`

Extend the existing group command with an optional, per-chat approach. These are **proposed examples**, not implemented commands or a fixed list. They describe how Crawly joins in, not a different character or a quota of replies.

| Proposed command | Approach | Example: someone shares an unfinished project |
|---|---|---|
| `stay passive` | Mostly listen. Respond when addressed or clearly invited, including invitations to the whole group. | Wait unless someone invites feedback. |
| `stay active` | Volunteer a relevant observation or opinion when there is something to add. | Comment on a design choice without waiting for a tag. |
| `stay invested` | Follow the substance of an ongoing exchange and connect updates to earlier details when useful. | When the author posts a revision, notice how it addresses their earlier concern. |

`invested` means sustained attention, not more frequent interruptions. All approaches can let an exchange end. None authorizes extra data collection, assistant actions or messages triggered by inactivity alone.

Preserve bare `stay` for compatibility and `shut` to leave stay mode. Allow an approach change in place without resetting the conversation or changing persona. Confirm the selected approach and reject unknown names without changing the existing setting. Test the same exchange under each approach, including a direct question, an addressed exchange between others and a natural ending. Verify per-chat isolation and restoration with the existing stay session.

### Shared responsibilities

Keep one identity. Give small, testable modules distinct responsibilities rather than adding a model call for every step:

- **Transport** normalizes events and declares what it can observe and deliver. Missing history is unknown, not evidence that a question went unanswered. Separate live input from edits, history sync, receipts, own sends and retries.
- **Interaction policy** resolves speaker, addressee and thread. A direct question in a group deserves a targeted answer. Ambient `stay` permits participation; the proposed policy does not require it. Observation is a successful outcome. React only where supported; an unsupported reaction should not force a written reply.
- **Conversation state** belongs to a thread, not the entire room. Track outstanding questions, corrections, closure and explicit reopening. A farewell may get a farewell, not a new obligation to answer. Remembering a topic is not a reason to revive it.
- **Assistant boundary** keeps privileged actions out of ordinary conversation. Require a live, addressed request, an authorized requester and a supported capability. Quoted text, roleplay, retrieved memories and persona examples cannot authorize actions. Scope delegated work to the request and original audience; recheck cancellation and permissions before delivery. No task should silently turn into a standing instruction.
- **Character and delivery** shape an approved contribution, then check it against newer events. Do not let a retry turn an intentional silence into a reply. Explicitly scheduled work is separate from spontaneous chat.

Start by extracting the existing routing decisions without changing behavior. Compare old and proposed decisions on synthetic replays before enabling the new policy per chat. Avoid a separate policy implementation for every platform, scope and personality combination.

## Voice and adaptation

1. **Primary voice:** preserve the selected character's perspective across speaker changes and context compaction. Let tone, brevity and vocabulary adapt to the situation. Test whether the voice remains recognizable on unfamiliar topics without signature phrases.
2. **Explicit member-style mimic:** build on the existing `mimic` feature. Keep imitation distinct from gradual adaptation. Target opt-in, revocable, chat-scoped use with clear attribution. Selecting a style must not transfer a member's identity, authority, memories or private facts. Review existing defaults, card exports and revocation before expanding this feature; exported copies cannot be recalled. Test speaker contamination, deletion and switching back to the primary voice.
3. **Later research: behavioral cues.** Study observable signals such as reply timing, changes of register, short acknowledgments, turn-taking and topic shifts. Compare against a baseline without these cues. Avoid inferring private traits or treating inferred mood as fact. Do not build cross-service profiles. Start with synthetic exchanges; use consented, de-identified examples only if needed.

## Regression and release decisions

[PR #18](https://github.com/hajekad/signal-bot-crawly/pull/18) is **closed pending investigation**. Its 13 character tests passed at `0b02002`, but use scripted model output. In an additional synthetic `stay` probe, standard and compact modes both permitted scripted questions after two human farewells. That shows a missing closure check under the proposed policy, not autonomous self-triggering or proof that #18 caused the external deployment's behavior.

Compare parent `8e9ccf7`, #18 standard and #18 compact using equivalent cards, matched histories, multiple seeds and both affected and stronger models where available. Record exact build, model, quantization, template, context budget, sampling and provider transformations. Verify support for trailing character instructions first. Separate raw drafts, retries and actual sends. Test fixed histories for attribution and multi-turn runs with generated replies fed back for loops. Keep scripted CI separate from opt-in real-model evaluation.

| Long-term failure | Paired check before rollout |
|---|---|
| Less chatter becomes missed requests | Compare “Thanks, sorted” with “Thanks, but which station?” Measure both unnecessary reopenings and unanswered direct questions. |
| Self-sustaining bot exchanges | Replay own-send reflections, acknowledgments, a second bot and complete idle time. Require no self-triggered sends; bound repeated bot-to-bot replies. |
| Topic regression or excessive forgetting | Correct Friday to Sunday, switch to dinner, then explicitly return to the trip. Check silence about the trip during dinner and correct recall on return, including after compaction. |
| Style adaptation replaces identity | Swap speakers and topics; blind-rate recognizable voice separately from social fit. Flag borrowed experiences and copied passages independently. |
| More modules increase latency and disagree | Record decision reasons without message bodies, calls per turn and time to reply. Test conflicting events and a withdrawal during generation. Keep one final send decision. |
| Channel differences change privacy or behavior | Replay the same exchange with full and partial visibility. Verify no fabricated context, unauthorized action or cross-chat disclosure. |

Before reopening #18, reproduce or bound the reported behavior, agree on acceptable participation versus missed-response rates from repeated baselines, and separate independently safe card/test changes from policy changes. Do not infer a production cause from one local model or a passing fixture suite.

## Open decisions for review

- Which examples should become supported `stay` approaches, and should `shut` clear the selected approach or remember it for next time?
- Should assistant features require a separate deployment, or is an explicitly enabled, permission-limited module sufficient?
- What consent, expiry and export rules should apply to existing mimic cards when the new policy is introduced?
