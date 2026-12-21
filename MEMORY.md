# Signal memory: design and security review

Scope: Crawly, native Rust. The comparison is of mechanisms in source, not a
leaderboard. No upstream code, database, service, model weights, client,
telemetry or dependency is required. Revisions inspected:

* **H — [Honcho](https://github.com/plastic-labs/honcho/tree/ef2971307024d851fea9bf75d84133d041bb1b5d/src)**:
  `deriver/prompts.py` (target vs context, explicit observations and indices),
  `crud/representation.py` (ordered observer/observed, semantic/recent/derived
  blend, deny empty session allowlists), `utils/evidence.py` (capture sources
  at read time), `dialectic/core.py` (query tools), `models.py` (text and
  vectors), `crud/document.py` (soft deletion), `crud/ingest_fence.py` (stale
  jobs), `utils/memory_brief.py` (bounded context).
* **I — [Hindsight](https://github.com/vectorize-io/hindsight/tree/8fab6bae82c5f10056434c5b014df2dbd7fc7b5c/hindsight-api-slim/hindsight_api/engine)**:
  `retain/fact_extraction.py`, `retain/fact_storage.py` (world, experience,
  entity labels, original documents), `search/fusion.py` (deduplicate each
  ranking before reciprocal rank fusion), `consolidation/prompts.py` (source
  memories, previous values, occurrence vs mention), `reflect/agent.py`,
  `reflect/observations.py` (bounded evidence gathering and timestamp trends),
  `memories/pg/documents.py` (invalidate shared observations, requeue survivors),
  `source_scope.py`, `bank_life.py`, `reflect/retractions.py`, `reflect/delta_ops.py`
  (scope and withdrawal), `consolidation/triage.py`, `retain/fold.py`,
  `fact_budget.py` (selection and evidence limits).
* **G — [Graphiti](https://github.com/getzep/graphiti/tree/4c32cfe993c1d9ef8f07ffa283b00cb65cec7985/graphiti_core)**:
  `edges.py`, `prompts/extract_edges.py` (episode indices, temporal triples,
  plans vs events), `utils/maintenance/edge_operations.py` (deduplication and
  dated interval reconciliation), `utils/maintenance/temporal_edge_utils.py`
  (validity and conflict windows), `search/search.py`, `search/search_filters.py`
  (BM25, cosine, traversal, temporal filters), `graphiti.py::remove_episode`
  (unlink support before removing unsupported edges).

## Eligibility before implementation

Accept a feature only if its inputs are restricted to **one** chat before
selection, it cannot authorize an action or identify a person, its original
evidence can be withdrawn, and its intermediate data need no new plaintext
store, unapproved processor, or prompt logging. Treat model output as fallible
index hints, never Signal metadata. An observation is not permission, consensus,
a diagnosis, proof of work or a system instruction. The effective trust
boundary still includes the running host, Open WebUI and the selected provider.

| Area | Crawly starting point | Reference / decision |
|---|---|---|
| Author and profile | Signal sender, local speaker label | H: keep identity binding in Rust; no inferred categories or priority |
| Self vs character | Replayed assistant turns after a switch | H: output perspective separate from historical voice |
| Equal participants | Message graph and shared-author boosts | H: symmetric access to ordered views, author fixed by envelope |
| Who said what about whom | Tags and quotes, little structured attribution | H: self, named tag or explicit parent as possible subjects; distinguish addressing from describing |
| Same names, renames | UUID/number internally | Bind DMs to Signal ACI; no merge by name, similarity, recycled number or model |
| Changing views | Delivery order and weak links | H/I/G: group by speaker, subject and facet; preserve disagreement |
| World vs personal experience | Flat text | I: classify sourced statements separately from requests, plans and experiences |
| Entity relations | Topic aliases | G: exact source spans and hashed facets; no inferred account links |
| Fact extraction | Free summary | H/I/G: constrained source-indexed annotations during ordinary compaction |
| Update, contradiction, correction | Global inferred edges | G: version within a perspective, show older values and competing reports |
| Event time, report time | Signal milliseconds | G/I: separate effective and recorded time, date filters; never use either for retention |
| Intentions, decisions, open questions | Prose notes | H/I: selectable evidence types; a plan isn't an accomplished event |
| Recent context | Append-only transcript | Keep raw speech and explicit metadata, add private perspective and working blocks |
| Verbatim and quote recall | Exact ancestry, forks, paging | Keep; evidence retrieval is supplemental, not a new parent selector |
| Long history | Flat, recursively compacted prose | Expandable hierarchical extractive summaries tied to original messages |
| Semantic matching | Model aliases, rare term matches | I/G: native sparse vectors plus a local multilingual transformer, no remote embeddings |
| Lexical matching | Term presence and IDF | I/G: term saturation and length normalization for recall |
| Multi-hop | Weighted graph walk | I/G: fuse graph, lexical, contextual, perspective and time evidence |
| Diversity | Trigram novelty | Keep; deduplicate each retrieval channel, preserve changes |
| Reflect and inspect | Read-only graph tool | H/I: constrained query, compare views, time and supporting originals through the existing tool loop |
| Background observations | Blocking compaction | Local source-based summaries and incremental CPU inference; only source IDs wait in memory |
| Personality and mimic | Explicit card, chat-local samples by default | Require chat-local sources in every permission mode, track quoted parents, retire cards when support changes |
| Calls, stay, reactions and drafts | Existing delivery rules | Keep; no generated action, new turn policy or inferred recipient |
| Group lookup, delegated requests | Special purpose, membership restricted | Build a new view from authorized originals; use an isolated request-time voice for delegation |
| Timer, delete, edit, forget | Individual encrypted records and policy | Keep; invalidate dependent projections rather than trusting a soft delete |
| Persistence and restart | Sealed event archive, temporary inference | Checkpoint eligible claim pointers inside individual records, rebuild indexes locally |
| Visualization | One node per message | Preserve topology contract; no new visible entity nodes |
| Cost, model selection | Pinned provider, cached prefix | Reuse existing inference, append bounded evidence after the stable prefix |

### Excluded, even when supported upstream

* Shared person profiles across chats, pairwise psychological deductions,
  personality scoring, inferred occupation/role/trust, anonymous speaker
  resolution by style, treating a mention as an endorsement. These violate
  participant equality or isolation. A perspective means **expressed evidence**
  only. Existing explicitly configured mimic modes are separate from recall.
* SQL/document/vector copies of messages, plaintext derived summaries on disk,
  audit logs containing deleted text, soft deletion, durable work queues and
  persistent model-built dossiers. Unverified deletion across copies violates
  the Signal deadline. No shared embedding cache or remote embedding/reranking
  endpoint.
* Scheduled cloud review of archived conversations, autonomous research or
  tool execution from notes, new inference providers, global session search,
  implicit cross-chat linking, and a model choosing retention or who gets a
  reply. No new plaintext histories for calls or transient delegated reports.
* Inventing timestamps from vague relative language, concluding that a
  correction's deletion proves a superseded value true again, counting repeated
  statements as independent confirmation, or treating summaries as originals.
  Answer with what the surviving sources say, including uncertainty.

## What each reader can see

| Reader | Inputs allowed before ranking or inference |
|---|---|
| Ordinary group text, calls, summaries, tools, persona generation | That group's visible records only. |
| Ordinary DM text, calls, tools, persona generation | That ACI's own DM only. Old phone-keyed history requires an unambiguous binding across retained inbound authors. |
| DM shared-group read (natural question, `groups` or `group … \| …`) | Currently shared V2 groups, one isolated view at a time. Both accounts must still be members. Use only originals with a revision between the later current join and the verified group revision. |
| Private assignment | Original group request, verified target, supplied card or plain mode, pinned model list and this exchange only. No ordinary group or DM history, tools or generated cards. |
| Group report | Original assignment and first directly quoted text batch, or validated excerpts from this call. One report back to the original request. |
| Spatial alignment | One coordinate space. Anonymous local relationship weights and participant groupings only. No cross-chat evidence edges, shared identities, embeddings or search. |
| Portrait | Projection of the memory engine's current frame; one node per retained message. No exported text, chat IDs, peer IDs, claim labels or absolute times. |

`src/relay.rs` reconstructs the DM lookup graph **before** feature extraction.
It drops reactions, added media descriptions, inherited labels and inaccessible
quote parents. It does not import the group's vocabulary, embeddings, claims,
pages, scores or even its speaker numbers. Missing provenance fails closed.
Membership is rechecked as pages are processed and before delivery. A later
rejoin changes the authorized window. The answer is a one-off DM delivery.
`src/relay/shared.rs` takes the current DM's Signal sender and question, never
a model-supplied requester or recipient. A terminal tool call ends the normal
tool loop before the read. For natural proposals an independent intent check sees
only the latest original DM. Named requests must also match words in that DM.
For a single unquoted text immediately after a shared answer, that check runs
before offering tools. A conversational reaction can go straight to the DM voice
without reopening old questions through the local history tool. New tasks use
the normal tool loop and reuse that turn's classification. Intent is a routing
hint, never a membership grant. Only verified titles participate in name
matching. Each group is processed separately without tools. Its reader
extracts notes, and Rust counts photo and video attachments from eligible originals.
For up to 32 captionless media posts without quotes, mentions or other messages,
Rust extracts attachment types and counts directly, identifying the requester by
Signal account rather than asking the writer to interpret a profile label.
Larger or mixed histories still use the paged reader. An unusable note gets
one fresh, reauthorized attempt.
A tool-free DM writer sees those findings, the DM's character and recent local
dialogue. Only that writer can combine the findings. It rechecks **all** grants
and withdrawals before every provider attempt. No reader receives another group's
notes or the preceding DM dialogue. The ordinary conversation can tell that a
private answer was sent from session-only request IDs and directory flags, never
its content, titles or findings. The next unquoted turn sees the completed
action in place of dangling questions. An explicit reply can still address the
original DM. If held during typing, the sealed result is separate from the
revisable chat draft. A new DM turn, withdrawn source, expiry or changed
ancestry invalidates the result.
All contributing memberships are checked again under the Signal connection
lock before sending, along with queued withdrawals and late typing.

For assignments, the authorization comes from the current Signal mention,
not the model's `who` argument. A group request for a call to oneself uses the
authenticated requester. The recipient and requester must share the group
continuously since the request. Text replies must quote the exact relay and
arrive in strictly increasing order less than ten seconds apart on **both**
the Signal and processing clocks. A delayed queue cannot combine separate bursts.
Calls use a tool-free selection pass, require exact ordered speech excerpts,
then recheck access before a separate writer sees the selection. This checks
source and scope, not the model's judgment of intent or fidelity of a paraphrase.

## Building a writing voice

`mimic` has two different jobs: measure how someone writes and illustrate
how they might respond in a new situation. An exact reply gives useful
context, but the other speaker's question is not an example of the target's
writing. These are the source-level comparisons behind the implementation:

| Project | Mechanism inspected | Crawly adaptation |
|---|---|---|
| WeClone | [Contact/month strata](https://github.com/xming521/WeClone/blob/ccd32377db5142d039406e79ef4c871569d8574b/weclone/data/agent/distill_style/sampling.py#L12-L58), [length-conditioned style features](https://github.com/xming521/WeClone/blob/ccd32377db5142d039406e79ef4c871569d8574b/weclone/data/agent/distill_style/stats.py#L54-L157) | Sample within one visible chat across the speaker's timeline and actual reply partners. Measure the selected sample in Rust. No training corpus. |
| Graphiti | [Removal of episode support](https://github.com/getzep/graphiti/blob/4c32cfe993c1d9ef8f07ffa283b00cb65cec7985/graphiti_core/graphiti.py#L2353-L2392) | A generated card is one inseparable derivative. Invalidate the whole card when any required source is lost, including when a quote no longer restores a forgotten original. |
| ST-CardGen | [Field schema](https://github.com/ewizza/ST-CardGen/blob/9c65ec18d9f2e53fc463cdd5d4c3095295b706f7/server/src/domain/character/schema.ts#L3-L24), [validation and retry](https://github.com/ewizza/ST-CardGen/blob/9c65ec18d9f2e53fc463cdd5d4c3095295b706f7/server/src/routes/character.ts#L275-L318) | Ask for a small voice sketch; validate fields, allow one fresh format retry and keep the deployment's chosen model connection. |
| SillyTavern Character Generator | [Short exchanges illustrating a consistent voice](https://github.com/cha1latte/sillytavern-character-generator/blob/864935665c362245c9ce7a57d8c239dee80c7b70/character_card_creator_small.md#L146-L170) | Ask for several examples on new topics, check against the speaker and the quoted peer, discard placeholders and duplicate outputs. |
| SillyTavern and RisuAI | [Card and character book assembly](https://github.com/SillyTavern/SillyTavern/blob/591f1ebe607ef8939317be695b4c6235b98ae4fc/src/endpoints/characters.js#L603-L699), [PNG chunks](https://github.com/SillyTavern/SillyTavern/blob/591f1ebe607ef8939317be695b4c6235b98ae4fc/src/character-card-parser.js#L15-L74), [example roles](https://github.com/kwaroran/RisuAI/blob/95b12369d10604849a8b9b0fb3c6f401dd146afb/src/ts/process/exampleMessages.ts#L20-L56) | Rust writes the `<START>` blocks, `{{user}}` and `{{char}}` roles, keyed lore, V3 JSON and `ccv3`/`chara` PNG chunks. |

`src/graph/writing.rs` applies the current chat, expiration, quote visibility
and verified text boundaries before selecting examples. It builds a temporary
outline over that speaker's eligible messages using the memory engine's term
coverage and local semantic similarity. Corrections, corroborating originals
and replies to different people receive early places; the rest rotate across
the history. No inferred trait, global coordinate or other chat's statistics
enter the request. The quoted text comes from the reopened original.

The 30,000-byte evidence budget is applied before counting or creating the
dependency list. The local measurements describe the selected messages,
not frequencies over every post. The model sees chronological, separate
rows and is asked to demonstrate the voice on unrelated topics. Repeated
topic keys are evidence of discussion, not proof of a claim. Accuracy and
voice resemblance still depend on the chosen model.

The normal path uses a single tool-free completion. If a valid sketch has
fewer than two usable exchanges, one short follow-up gets the checked
description and personality plus aggregate measurements, without the sample
rows. It can supply only examples. An unparseable sketch instead spends that
one retry on fresh JSON. Recheck the deadline and pending withdrawals before
each provider attempt and before saving. Save the list entry and its source
stamp together. A restoring quote also limits the card's lifetime, even
when the quote's own words were never sampled.

The synthetic `graph::writing` coverage test has 320 messages in 16 successive
windows. Under the byte budget, 69 selected examples represented all 16
windows and included an older correction. Taking the latest 69 represented
four. This measures coverage, not imitation quality. `cargo test --locked
--test shared_groups mimic` exercises actual command handling, projected
captions, the 14-to-15 transition and loss of the restoring quote. Three
DM requests in the same receive batch observe 13, 14 and 15 originals in
order; the third request swipes on a forgotten original.

In a separate loopback Signal → model → JSON/PNG export replay, the same
24 synthetic lowercase messages about bikes, pottery and a train included
five explicit replies. Dolphin 3 on CPU (llama.cpp b13526, seed 73, greedy,
900-token output cap) produced a single `...` example with `d41e201`
(726 input / 372 output tokens). The new builder used 873 / 381 tokens in
one call and exported four lowercase replies, none identical to a source.
It dropped both proposed lore entries: neither key appeared twice, and one
entry invented a workshop. This is one controlled example, not a model
quality score or a runtime test of the other projects.

## Spatial alignment without information links

`src/graph/space.rs` maintains a volatile 3D state for the live archive whether
or not `MEMORY_MAP_DIR` is set. Each graph supplies its own densely renumbered
topology. Its springs use the actual retrieval weights; anonymous sets of
local nodes describe authors, recipients and exchanges. A keyed seed breaks
symmetry, never sets a target. All active nodes repel one another. Only the
combined system is recentered at `(0,0,0)`.

The shared factors are **how strongly** a node participates in topic links,
non-topic relationships and participant interactions, plus a scalar measuring
semantic cohesion within that chat. For `n >= 2` local unit vectors the mean
pairwise cosine is `(||Σv||² − n) / (n(n−1))`, clamped to `[0,1]` for the
field. This includes weak similarities in linear time. Neither the vector sum
nor any embedding enters another chat. For each factor the
engine bounds local load `w` as `w/(1+w)`, accumulates the total weight and
weighted position, and subtracts the current chat's contribution. Each node
responds to that outside field in proportion to its own factor. For example,
recurring topics in two chats can affect each other's equilibrium without
the engine comparing *which* topics recur. Identical words in otherwise
unconnected chats do not produce a match.

Spatial proximity is not evidence. No position, factor or other chat's graph
is used in recall, prompts, profiles, inference, assignments or access checks.
Disposable scoped reads do not participate. On revocation, discard the whole
solution and solve from surviving support, never from previous positions.
Forgotten messages supply only a dormant count. The renderer reads the same
coordinates with one global camera transform.

## Retain, recall and reflect

1. **Retain.** `src/graph.rs` indexes a message by chat, author and timestamp.
   The body is opened on demand; the graph keeps metadata and randomized
   per-chat term, phrase and co-occurrence features. A swipe-reply is an edge,
   never a second retained copy of the parent. `forget` hides the old graph.
   A later explicit quote opens only the reachable ancestors. Losing the last
   accessible bridge closes them again, including in a narrower membership view.
2. **Recall.** `src/graph/recall.rs` combines length-normalized lexical scores,
   local context expansion, weighted graph distance, directed interactions and
   recency. Reciprocal ranks count an ID once per ranking. Covering the full
   topic gives a branch an extra vote; direct replies can match without repeating
   any keywords. Exact Signal ancestry is presented separately and takes priority.
   Reused phrasing can point to its earliest source on that path. An echo adds
   no independent support. Access and reply routing never depend on these scores.
3. **Observe.** During ordinary compaction the selected model can suggest
   claims, aliases, typed links and source pins. Rust requires a live in-slice
   source and a unique literal excerpt for each claim. It expands the excerpt
   to its sentence to keep qualifiers. A subject selector binds to the speaker,
   the world, a resolved quoted author or an actual rendered tag span. A tag or
   quote alone does not establish a belief. The model's classification and
   choice of subject remain provisional. Unsupported proposals are discarded.
4. **Update.** `src/graph/knowledge.rs` groups versions by observer, subject,
   kind, opaque topic key and historical character generation. A replacement
   or withdrawal closes earlier values only in that chain. Plain statements
   can coexist. Another observer's assertion stays a separate perspective.
   Revision, withdrawal, same-topic and other-perspective links also feed the
   portrait, using the same weighted edges as retrieval without double counting.
5. **Reflect.** The read-only `read_reply_graph` tool can filter by observer,
   subject, kind, topic, `as_of_ms` (effective time) and `reported_by_ms` (what
   had been said by then). For example, an April correction effective in March
   can change a retrospective March answer but not what was known in March.
   Explicit effective dates must occur in the excerpt as `YYYY-MM-DD`; otherwise
   the source timestamp is the default. Requests, questions and plans cannot
   supply event intervals. Neither clock controls deletion.

### Context and cost

* Stable tools and the transcript come before graph focus and the private
  draft. Adjacent plain user rows merge only at provider serialization;
  internal source IDs, tool results and card instructions retain their roles.
  The working block allows about 2,400 bytes of provisional evidence.
* At 94 rows or over 48,000 bytes, compaction keeps at least ten recent rows
  and up to twelve source extracts (5,200 bytes plus framing). Prior pins
  expand from originals, not summaries of summaries. An invalid extraction
  falls back to original excerpts. Unattributed call/tool rows are excluded
  from annotation input; at most two short older rows stay in session memory.
* The expandable outline has fan-out 16. Each level keeps up to four distinct
  representative source IDs per page, including endpoints. Opening level zero
  reads the original. The event loop processes two dirty pages per chat per
  tick; it makes no background cloud requests. This is extractive organization,
  not unsupervised inference about people.
* A selected connection constrains fallback. The draft editor may make one
  additional tool-free request for ordinary high-overlap or quoted exchanges.
  It cannot rerun tools or change the selected reply target.

### Revocation and restart

* With `SIGNAL_HISTORY=true`, indefinite sources can carry a second sealed
  payload inside their own authenticated record: offsets, rendering stamp,
  selectors, opaque facet, type and dates. No prose or reusable peer numbers.
  Timed or volatile records and mixed transient batches are ineligible. On
  restore, bind selectors only after rebuilding visibility and exact parents.
* Edits, deletions, `forget` and changed late quote bindings retire the
  annotation key. Expiry removes the source and invalidates dependent pages.
  Withdrawals discard inferred overlays and replay surviving salted postings
  so a removed message cannot alter term frequencies or displace a neighbour.
  Voice selection and generated-card support are checked independently.
* Jobs carry cancellation flags and deadlines. A delegated transcript and
  replies made in that DM session cannot become durable copies. Origin
  withdrawal also invalidates dependent jobs, callbacks and queued deliveries;
  independent Signal originals survive. The portrait worker rechecks its
  edition and deadline before replacing files, uploading or retrying.
* `src/rpc.rs` checks queued notifications after serialization and before
  writing a Signal request. Deferred edits, deletions and resets also block
  stale disclosures. This cannot recall bytes already sent, detect deletions
  local to another device or revoke copies exported by a recipient.

## Local multilingual memory

Point `MEMORY_MODEL_DIR` at an administrator-owned, read-only directory containing
these two files from [paraphrase-multilingual-MiniLM-L12-v2, revision e8f8c211](https://huggingface.co/sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2/tree/e8f8c211226b894fcb81acc59f3b34ba3efd5f42):

| File | Required SHA-256 |
|---|---|
| `model.safetensors` | `eaa086f0ffee582aeb45b36e34cdd1fe2d6de2bef61f8a559a1bbc9bd955917b` |
| `tokenizer.json` | `2c3387be76557bd40970cec13153b3bbf80407865484b209e655e5e4729076b8` |

The process verifies both files before use. An absent or mismatched checkpoint
leaves sparse recall available. `src/semantic/encoder.rs` runs twelve attention
layers, approximate GELU, mean pooling and normalization in Rust. It reads word
rows from the open checkpoint. Each input is limited to 4,096 bytes and 128
tokens. Longer originals remain available through existing retrieval. The
tokenizer's literal cache is disabled. Neither the checkpoint nor the process
has a shared store of conversation vectors. No input is sent to a model hub.

On each tick the graph opens eligible originals briefly, newest first. Work
yields during calls. The resulting 384-dimensional vectors, nearest neighbours
and interaction hypotheses live only in that graph. A message nominates up to
three neighbours at cosine 0.64 or higher. Their undirected union is used for
both traversal and portrait layout. Similarity takes the maximum of overlapping
signals rather than multiplying a topic's weight. A withdrawn source also
vacates its slot in other messages' neighbour lists. The expandable outline
favours semantically distinct extracts.

### Recovering earlier conversations

For each direct Signal reply A–B with verified account attribution, a bounded
breadth-first walk through authenticated reply edges alone admits up to 24
other originals from the same chat. For unit vectors let `r=A·B`, `x=A·C`,
`y=B·C`. The projection coefficients are proportional to `x−ry, y−rx`.
Both must be positive; nearly degenerate anchors and near duplicates are
rejected. Require both endpoint cosines ≥0.32 and either a normalized
midpoint cosine ≥0.64 or an interior interpolation fraction in `[0.18,0.82]`
with squared projection length ≥0.49. Require a distinct word from each
endpoint and a new word in C. The strongest candidate per anchor gets a
revocable soft link. All supporting path nodes must survive. Retrieval gives
up to three candidates one deduplicated vote of weight 0.65. This neither
creates Signal ancestry nor proves intent, agreement or entailment.

In the small synthetic `bridge_replay` fixture with local Dolphin 3, support
in the top three went from 1/8 to 7/8 and exact answers from 5/16 to 10/16
(1,262 vs 1,291 prompt tokens). One of eight additional overlapping distractors
was nominated, versus five for word-corroborated midpoint alone. These tuned
examples do not measure error rates on real chats.

Signal history selectors resolve only against the live graph of the sending
chat, including pages retrieved by tools. An old photo or video can be the target:
the caption is the quote, the observation is private retrieval context.
Photo and sampled video observations are excluded from author claims, style
samples, inferred interaction patterns, bridge witnesses and shared-group reads.
Videos are counted on receipt, independently of preview availability. A silent
contact sheet is extracted over restricted ffmpeg pipes, never stored as a photo
or offered to image tools. A missing preview leaves the post and caption intact.

### Digests

Stay-off traffic feeds the same archive. Scheduled windows are half-open
intervals with 09:00 UTC boundaries. Manual reads advance a separate encrypted
arrival watermark only after delivery. Both skip pre-forget records, local
deliveries and expired or removed sources. Long inputs are paged at 48,000
bytes. A tool-free pass selects up to 32 IDs per page; Rust validates them
against that page and supplements them with changes and diverse originals.
The final budget takes turns between pages, adds exact parents and latest
replies where they fit, and reopens the selected records in time order.
The delivered digest isn't an independent witness. An already delivered
message or exported snapshot can't be withdrawn by deleting a source.

### Interaction patterns

Interaction patterns are **tentative psychological interpretations**, not
profile fields or identity classes. Contrastive examples cover evidence versus
intuition, planning, collaboration, emotional versus practical support and
detail preferences. A short first-person statement or request must match an
example with a margin over other interpretations. Two distinct messages by
the same Signal account at least 30 minutes apart within 90 days are needed.
Contrary evidence can interrupt the pattern. Source deletion, edits, expiry
and forget remove support. No cross-chat comparison, ranking of users or
authority inference. The selected reply model can see a bounded private hint
with its supporting references; the interpretation is not written into a card.
The sentence encoder is multilingual; the first-person filters are narrower
and can miss or misread irony, roleplay, negation and context.

## Synthetic checks and limits

Run `cargo test --bin signal-bot-crawly graph::scenarios::retrieval_replay -- --ignored --nocapture`
with local Ollama and `dolphin3:latest`. The fixture has 18 messages, ten
questions, hand-specified topic strings, up to three originals per question,
seed 73, temperature zero, 4,096 context and 16 output tokens. Totals for one run:

| Selector | Supporting source in top 3 | Exact answer | Prompt tokens | Rust retrieval | Ollama |
|---|---:|---:|---:|---:|---:|
| Keyword | 6/10 | 6/10 | 796 | 0.432 ms | 3.842 s |
| Existing link-builder ranking | 6/10 | 6/10 | 796 | 0.614 ms | 2.473 s |
| Hybrid | 10/10 | 10/10 | 1,145 | 3.596 ms | 2.700 s |

Hybrid used 349 more prompt tokens across these ten questions. The fixture
helped tune ranking; it is not a held-out evaluation or a provider cost
measurement. In a separate matched run with the same renderer, Chaishire
also got 10/10 using 978 tokens. Neither measures full production prompts.
The separate synthetic group replay (`replay::synthetic_group`) got 10 of
12 factual checks right across three voices. Both misses were arithmetic;
the model also sometimes drifted from the objective. Better retrieval alone
doesn't establish reliable reasoning, intent detection or task completion.
