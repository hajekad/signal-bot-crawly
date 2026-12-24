//! Signal calls. Crawly answers 1:1 calls from people allowed to DM it and joins group calls
//! in its groups: it listens (speech recognition), answers in the chat's persona or as itself
//! (speech synthesis), sees cameras, and shows pictures on its own. Slow tools run in the
//! background, so it keeps talking while they work, and what they make is also sent to the
//! chat. It also places calls people ask for (`schedule_call`): a wake-up call, a reminder.
//!
//! signal-cli runs one `signal-call-tunnel` per call, which exchanges 48 kHz mono PCM over a
//! Unix socket (`unix:<path>` in the call events) and video over `<path>.video` (see the
//! tunnel's `video.rs`). Everything stays in memory; the call's transcript goes into the DM
//! conversation afterwards, except for delegated calls, which have no shared history.

use crate::memory::ChatMessage;
use crate::{agent, audio, cards, channel, rpc, signal, store, tavern, voice};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// 10 ms of call audio, in bytes (48 kHz, 16-bit mono).
const WINDOW: usize = 960;
/// Speech starts after this many loud windows in a row...
const START_WINDOWS: usize = 3;
/// ...and ends after this much quiet.
const END_SILENCE: usize = 45;
/// Audio kept from just before speech started.
const PRE_ROLL: usize = 30;
/// Shorter bursts are noise, not speech.
const MIN_SPEECH: usize = 20;
/// One utterance is cut off here (30 s).
const MAX_SPEECH: usize = 1500;
/// They talk over Crawly for this long: it stops talking (longer in group calls, where
/// people also talk among themselves).
const BARGE_IN: usize = 30;
const BARGE_IN_GROUP: usize = 70;
/// Crawly's speech, in characters per second (to tell how far it got when cut off)
const SPOKEN_CHARS_PER_SEC: f64 = 15.0;
/// 1 s of call audio, in bytes.
const SECOND: usize = 96_000;
/// After answering someone in a group call, their next words are for Crawly this long.
const FOLLOW_UP: Duration = Duration::from_secs(25);
/// After an utterance, wait this long for the next one (people clarify mid-thought).
const ANSWER_SETTLE: Duration = Duration::from_millis(450);
/// Never hold an answer longer than this while speech recognition catches up.
const MAX_ANSWER_SETTLE: Duration = Duration::from_secs(3);
/// A placed call nobody picks up is tried this often, this far apart.
pub const CALL_TRIES: u32 = 2;
const RETRY_AFTER: u64 = 120;
/// Background tasks at once per call.
const MAX_JOBS: usize = 4;
/// Crawly's camera picture.
const CAMERA_SIDE: u32 = 960;
/// Camera frames this different (mean of 0-255 on a small grayscale copy) are a change.
const CAMERA_CHANGE: u32 = 14;
const CAMERA_MIN_GAP: Duration = Duration::from_secs(3);

pub struct Settings {
    pub endpoint: rpc::Endpoint,
    pub dm_allow: Vec<String>,
    pub model: String,
    /// Models for calls instead of the chat's (CALL_MODEL; empty = the chat's)
    pub call_model: String,
    pub bot_name: String,
    /// The bot account's UUID or number, for its default profile picture when no persona is on.
    pub own_id: String,
    pub dm_prompt: String,
    pub store_path: String,
    pub cards_dir: String,
    pub state_key: String,
}

/// Each chat's conversation as the main loop last left it: (their name, messages).
type Histories = HashMap<String, (HistoryLease, crate::crypto::Private)>;

#[derive(Clone)]
pub(crate) struct HistoryLease {
    until: i64,
    revoked: Arc<AtomicBool>,
}

impl HistoryLease {
    fn empty() -> Self {
        Self {
            until: i64::MAX,
            revoked: Arc::default(),
        }
    }
    pub(crate) fn live(&self) -> bool {
        !self.revoked.load(Ordering::Acquire) && self.until > crate::retention::now()
    }

    pub(crate) fn deadline(&self) -> i64 {
        if self.live() {
            self.until
        } else {
            0
        }
    }
}
static HISTORIES: Mutex<Option<Histories>> = Mutex::new(None);
/// Calls that ended, as (chat, transcript), for the main loop to add to the conversation.
static FINISHED: Mutex<Vec<(Arc<CallGuard>, crate::crypto::Private)>> = Mutex::new(Vec::new());

// Keep the guard registered through the queue handoff, even for calls that
// started with no history entry. A later fresh history cannot revive a call.
struct CallGuard {
    lease: HistoryLease,
    history_until: AtomicI64,
    origin: Option<String>,
}
static CALL_GUARDS: Mutex<Vec<(String, std::sync::Weak<CallGuard>)>> = Mutex::new(Vec::new());

pub fn active() -> bool {
    CALL_GUARDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(_, g)| g.strong_count() > 0)
}

impl CallGuard {
    fn register(chat: &str, planned: Option<&Planned>) -> Arc<Self> {
        let assignment = planned.and_then(|p| p.assignment.as_ref());
        let h = HISTORIES.lock().unwrap_or_else(|e| e.into_inner());
        let until = if assignment.is_some() {
            i64::MAX
        } else {
            h.as_ref()
                .and_then(|m| m.get(chat))
                .filter(|(l, _)| l.live())
                .map_or(i64::MAX, |(l, _)| l.until)
        };
        let guard = Arc::new(Self {
            lease: HistoryLease {
                until: planned.map_or(i64::MAX, |p| p.until),
                revoked: planned.map(|p| p.revoked.clone()).unwrap_or_default(),
            },
            history_until: AtomicI64::new(until),
            origin: planned
                .filter(|p| p.assignment.is_some())
                .map(|p| p.report_to.clone()),
        });
        if assignment.is_none() {
            bind_transcript(chat, &guard.lease.revoked);
        }
        let mut guards = CALL_GUARDS.lock().unwrap_or_else(|e| e.into_inner());
        guards.retain(|(_, g)| g.strong_count() > 0);
        guards.push((chat.into(), Arc::downgrade(&guard)));
        guard
    }

    fn update(chat: &str, until: Option<i64>) {
        CALL_GUARDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(key, weak)| {
                let Some(g) = weak.upgrade() else {
                    return false;
                };
                if key == chat {
                    match until {
                        None => g.lease.revoked.store(true, Ordering::Release),
                        Some(deadline) if g.origin.is_none() => {
                            g.history_until.fetch_min(deadline, Ordering::AcqRel);
                        }
                        _ => {}
                    }
                }
                true
            });
    }

    fn snapshot(&self) -> HistoryLease {
        HistoryLease {
            until: self
                .lease
                .until
                .min(self.history_until.load(Ordering::Acquire)),
            revoked: self.lease.revoked.clone(),
        }
    }

    fn live(&self) -> bool {
        self.lease.live() && self.history_until.load(Ordering::Acquire) > crate::retention::now()
    }
}

/// The main loop's latest copy of a conversation, so a call can pick it up.
pub fn note_history(chat: &str, name: &str, messages: &[ChatMessage], deadline: i64) {
    let mut h = HISTORIES.lock().unwrap_or_else(|e| e.into_inner());
    CallGuard::update(chat, (!messages.is_empty()).then_some(deadline));
    let map = h.get_or_insert_with(HashMap::new);
    let mut lease = map
        .remove(chat)
        .map(|(lease, _)| lease)
        .unwrap_or_else(HistoryLease::empty);
    if messages.is_empty() {
        lease.revoked.store(true, Ordering::Release);
        return;
    }
    lease.until = deadline;
    let rows: Vec<_> = messages
        .iter()
        .map(|m| (&m.role, &m.content, m.node, &m.pins))
        .collect();
    map.insert(
        chat.into(),
        (lease, crate::crypto::Private::new(&(name, rows))),
    );
}

pub fn history(chat: &str) -> (String, Vec<ChatMessage>) {
    history_snapshot(chat).0
}

fn history_snapshot(chat: &str) -> ((String, Vec<ChatMessage>), HistoryLease) {
    let h = HISTORIES.lock().unwrap_or_else(|e| e.into_inner());
    let Some((lease, sealed)) = h
        .as_ref()
        .and_then(|h| h.get(chat))
        .filter(|(lease, _)| lease.live())
    else {
        return (Default::default(), HistoryLease::empty());
    };
    type Row = (String, String, Option<usize>, Vec<usize>);
    let (name, rows): (String, Vec<Row>) = sealed.read();
    (
        (
            name,
            rows.into_iter()
                .map(|(role, content, node, pins)| ChatMessage {
                    role,
                    content,
                    node,
                    pins,
                })
                .collect(),
        ),
        lease.clone(),
    )
}

/// Who a planned call goes to.
#[derive(Clone, Debug)]
pub enum Target {
    /// A person, by number or UUID
    Person { id: String, name: String },
    /// A group, by its base64 id
    Group { id: String, name: String },
}

/// The request-time scope of a group-to-person call, including the group's
/// resolved model list (which respects its connection pin).
#[derive(Clone, Debug)]
pub struct Assignment {
    pub requester: String,
    pub source: i64,
    pub revision: Option<u32>,
    pub until: i64,
    pub card_id: Option<String>,
    pub model: String,
}

impl Assignment {
    fn within_membership(&self, window: Option<(u32, u32)>) -> bool {
        window.is_some_and(|(start, end)| self.revision.is_some_and(|r| (start..=end).contains(&r)))
    }

    fn authorized(&self, p: &Planned) -> bool {
        !is_cancelled(p)
            && self.within_membership(signal::membership(&p.report_to, &self.requester))
            && self.within_membership(signal::membership(&p.report_to, p.target.id()))
            && !signal::pending_withdrawal(&[&p.report_to, p.target.id(), &self.requester])
            && !is_cancelled(p)
    }

    fn card_available(&self, s: &Settings, group: &str) -> bool {
        self.card_id.as_ref().is_none_or(|id| {
            cards::CardStore::open_migrating(&s.cards_dir, &s.state_key, &s.state_key)
                .selected_card(group, id)
                .is_some()
        })
    }

    fn send_report(&self, s: &Settings, p: &Planned, text: &str) {
        if !self.authorized(p) {
            return;
        }
        let character = match &self.card_id {
            Some(id) => {
                let Some(card) =
                    cards::CardStore::open_migrating(&s.cards_dir, &s.state_key, &s.state_key)
                        .selected_card(&p.report_to, id)
                else {
                    return;
                };
                Some(card.display_name().to_owned())
            }
            None => None,
        };
        let source = channel::Message {
            group_id: Some(p.report_to.clone()),
            sender_uuid: Some(self.requester.clone()),
            timestamp: self.source,
            text: p.purpose.clone(),
            ..Default::default()
        };
        let _ = signal::send_report(
            &p.report_to,
            text,
            &source,
            character.as_deref(),
            p.target.id(),
            || !is_cancelled(p) && self.card_available(s, &p.report_to),
        );
    }
}

/// A call to place later.
#[derive(Clone, Debug)]
pub struct Planned {
    pub until: i64,
    /// Originating ACI, Signal message and expiry for a group-to-person call.
    pub assignment: Option<Assignment>,
    pub revoked: Arc<AtomicBool>,
    /// UNIX seconds
    pub due: u64,
    pub target: Target,
    /// What the call is for, in the asker's words
    pub purpose: String,
    pub asked_by: String,
    /// The chat it was asked in, told when nobody answers
    pub report_to: String,
    pub tries: u32,
}

/// Calls to place, soonest first. In memory only, like the conversations.
static PLANNED: Mutex<Vec<Planned>> = Mutex::new(Vec::new());
type InFlight = (String, Option<i64>, String, std::sync::Weak<AtomicBool>);
static IN_FLIGHT: Mutex<Vec<InFlight>> = Mutex::new(Vec::new());
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether calls are on (answering, and placing planned ones).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

impl Target {
    pub fn id(&self) -> &str {
        match self {
            Target::Person { id, .. } | Target::Group { id, .. } => id,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Target::Person { name, .. } | Target::Group { name, .. } => name,
        }
    }
}

/// Targets whose calls were called off, so a call ringing right now stops too.
static CANCELLED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Place a call later. One planned call per person or group: a new one replaces the old.
pub fn plan(call: Planned) {
    if call.tries == 0 && call.assignment.is_none() {
        bind_transcript(&call.report_to, &call.revoked);
    }
    let mut planned = PLANNED.lock().unwrap_or_else(|e| e.into_inner());
    // A retry can race a withdrawal or a newer request while the old call ends.
    if call.tries > 0
        && (is_cancelled(&call)
            || planned
                .iter()
                .any(|p| p.target.id() == call.target.id() && p.report_to == call.report_to))
    {
        return;
    }
    planned.retain(|p| p.target.id() != call.target.id() || p.report_to != call.report_to);
    CANCELLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(chat, id)| chat != &call.report_to || id != call.target.id());
    planned.push(call);
    planned.sort_by_key(|p| p.due);
}

/// Call off the calls asked for in `chat` (to `target` only, if given), including one that's
/// ringing now. Returns the names of whom they'd have called.
pub fn cancel(chat: &str, target: Option<&str>) -> Vec<String> {
    let mut planned = PLANNED.lock().unwrap_or_else(|e| e.into_inner());
    for (origin, _, id, token) in IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        if origin == chat && target.is_none_or(|t| t == id) {
            if let Some(token) = token.upgrade() {
                token.store(true, Ordering::Release);
            }
        }
    }
    let mut names = Vec::new();
    let mut cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    planned.retain(|p| {
        let hit = p.report_to == chat && target.is_none_or(|t| t == p.target.id());
        if hit {
            names.push(p.target.name().to_string());
            cancelled.push((chat.into(), p.target.id().to_string()));
        }
        !hit
    });
    let ringing = RINGING_NOW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some((report_to, id, name, revoked)) = ringing {
        if report_to == chat && target.is_none_or(|t| t == id) {
            revoked.store(true, Ordering::Release);
            cancelled.push((chat.into(), id));
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// The planned call ringing right now: origin, target, name, cancellation token.
type RingingTarget = (String, String, String, Arc<AtomicBool>);
static RINGING_NOW: Mutex<Option<RingingTarget>> = Mutex::new(None);

fn is_cancelled(p: &Planned) -> bool {
    p.until <= crate::retention::now()
        || p.revoked.load(Ordering::Acquire)
        || CANCELLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(chat, id)| chat == &p.report_to && id == p.target.id())
        || p.assignment
            .as_ref()
            .is_some_and(|a| a.until <= crate::retention::now())
}

pub fn invalidate_request(chat: &str, ts: Option<i64>) {
    CallGuard::update(chat, None);
    // A previous assignment may already be part of a compacted DM turn.
    // Retire that working session on an origin withdrawal. Signal originals
    // in the destination are independent and can be reopened on the next turn.
    TRANSCRIPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(origin, _, weak)| {
            let Some(token) = weak.upgrade() else {
                return false;
            };
            if origin == chat {
                token.revoke();
            }
            true
        });
    // Ordinary plans don't carry a source timestamp. Conservatively invalidate
    // them on a withdrawal in their chat, including during the dialing gap.
    let affected = |origin: &str, source: Option<i64>, target: &str| {
        (origin == chat && (source.is_none() || ts.is_none() || source == ts))
            || (ts.is_none() && signal::recipient(target) == signal::recipient(chat))
    };
    let mut planned = PLANNED.lock().unwrap_or_else(|e| e.into_inner());
    planned.retain(|p| {
        !affected(
            &p.report_to,
            p.assignment.as_ref().map(|a| a.source),
            p.target.id(),
        )
    });
    IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).retain(
        |(origin, source, target, token)| {
            let Some(token) = token.upgrade() else {
                return false;
            };
            if affected(origin, *source, target) {
                token.store(true, Ordering::Release)
            }
            true
        },
    );
}

/// The calls waiting to be placed.
pub fn planned() -> Vec<Planned> {
    let mut plans = PLANNED.lock().unwrap_or_else(|e| e.into_inner());
    plans.retain(|p| !is_cancelled(p));
    plans.clone()
}

fn take_due(now: u64) -> Option<Planned> {
    let mut planned = PLANNED.lock().unwrap_or_else(|e| e.into_inner());
    planned.retain(|p| !is_cancelled(p));
    let i = planned.iter().position(|p| p.due <= now)?;
    let p = planned.remove(i);
    let mut running = IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    running.retain(|(_, _, _, token)| token.strong_count() > 0);
    running.push((
        p.report_to.clone(),
        p.assignment.as_ref().map(|a| a.source),
        p.target.id().into(),
        Arc::downgrade(&p.revoked),
    ));
    Some(p)
}

/// Nobody took the call: try again later, or tell the chat it was asked in.
fn not_reached(mut call: Planned, s: &Settings) {
    if is_cancelled(&call) {
        return;
    }
    call.tries += 1;
    if call.tries < CALL_TRIES {
        if call.assignment.is_none() {
            println!("Planned call did not connect, trying again later");
        }
        call.due = crate::scheduler::now_timestamp() + RETRY_AFTER;
        plan(call);
        return;
    }
    let who = match &call.target {
        Target::Person { name, .. } | Target::Group { name, .. } => name.clone(),
    };
    let mut text=format!("I tried to reach {who} {CALL_TRIES} times. The call didn't connect, and I can't tell whether it rang.");
    if let Some(a) = &call.assignment {
        if a.requester != call.target.id() {
            text.push_str(" If they didn't see a call, ask them to message me on Signal first.");
        }
        a.send_report(s, &call, &text);
        return;
    }
    let job = agent::Job::new(&call.report_to, call.until);
    if !job.valid() || is_cancelled(&call) {
        return;
    }
    if signal::send_message_when(&call.report_to, &text, || {
        job.live() && !is_cancelled(&call)
    })
    .is_err()
        || is_cancelled(&call)
    {
        return;
    }
    agent::delivered(
        &job,
        &format!(
            "(You tried to call {} as asked ({}). No connection; ringing unconfirmed.)",
            who, call.purpose
        ),
    );
}

/// Names of the people in each chat, as the main loop knows them: (name, number or UUID).
type People = HashMap<String, Vec<(String, String)>>;
static PEOPLE: Mutex<Option<People>> = Mutex::new(None);

/// The main loop's latest list of who is in a chat.
pub fn note_people(chat: &str, people: &[(String, String)]) {
    let mut p = PEOPLE.lock().unwrap_or_else(|e| e.into_inner());
    p.get_or_insert_with(HashMap::new)
        .insert(chat.to_string(), people.to_vec());
}

/// Who is in a chat: (name, number or UUID).
pub fn people(chat: &str) -> Vec<(String, String)> {
    let p = PEOPLE.lock().unwrap_or_else(|e| e.into_inner());
    p.as_ref()
        .and_then(|m| m.get(chat).cloned())
        .unwrap_or_default()
}

// One revocation flag per recipient working session. Only routing keys and
// weak references live here, at most one entry per distinct origin, not one
// per call. Dropping the session immediately detaches all its dependencies.
type TranscriptSource = (String, String, std::sync::Weak<TranscriptState>);
static TRANSCRIPTS: Mutex<Vec<TranscriptSource>> = Mutex::new(Vec::new());

#[derive(Default)]
pub(crate) struct TranscriptScope(Option<Arc<TranscriptState>>);

/// Plan cancellation must not cancel the underlying transcript. Revocation
/// flows only from the session to work that could have read its contents.
#[derive(Default)]
struct TranscriptState {
    revoked: AtomicBool,
    dependents: Mutex<Vec<std::sync::Weak<AtomicBool>>>,
}

impl TranscriptState {
    fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        for flag in self
            .dependents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            if let Some(flag) = flag.upgrade() {
                flag.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for TranscriptState {
    fn drop(&mut self) {
        self.revoke();
    }
}

pub(crate) fn bind_transcript(chat: &str, flag: &Arc<AtomicBool>) {
    let sources = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    for (_, dm, source) in sources.iter() {
        if signal::recipient(dm) != signal::recipient(chat) {
            continue;
        }
        let Some(state) = source.upgrade() else {
            continue;
        };
        let mut jobs = state.dependents.lock().unwrap_or_else(|e| e.into_inner());
        if state.revoked.load(Ordering::Acquire) {
            flag.store(true, Ordering::Release);
        } else {
            let weak = Arc::downgrade(flag);
            jobs.retain(|w| w.strong_count() > 0);
            if !jobs.iter().any(|w| w.ptr_eq(&weak)) {
                jobs.push(weak);
            }
        }
    }
}

impl TranscriptScope {
    pub fn revoked(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|t| t.revoked.load(Ordering::Acquire))
    }

    pub fn delegated(&self) -> bool {
        self.0.is_some()
    }

    pub fn remember(&mut self, chat: &str, origin: &str) {
        let token = self.0.get_or_insert_with(Arc::default);
        let mut sources = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        sources.retain(|(_, _, t)| t.strong_count() > 0);
        let weak = Arc::downgrade(token);
        if !sources
            .iter()
            .any(|(g, _, t)| g == origin && t.ptr_eq(&weak))
        {
            sources.push((origin.into(), chat.into(), weak));
        }
    }
}

/// Fence disclosure while the withdrawal is still queued on the socket,
/// including a group reset processed after this tick's expiry sweep.
pub fn transcript_blocked(chats: &[&str], withdrawal: Option<&str>) -> bool {
    TRANSCRIPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(group, dm, weak)| {
            (chats.contains(&dm.as_str()) || chats.contains(&signal::recipient(dm)))
                && weak.upgrade().is_some_and(|token| {
                    withdrawal == Some(group.as_str()) || token.revoked.load(Ordering::Acquire)
                })
        })
}

/// Transfer directly into the main loop's session, retaining the deadline
/// and origin before the last in-flight token can disappear.
pub fn take_finished(
    archive: &mut crate::graph::Archive,
) -> impl Iterator<Item = (String, String, i64)> + '_ {
    std::mem::take(&mut *FINISHED.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .filter_map(move |(guard, m)| {
            guard.live().then(|| {
                let (chat, transcript) = m.read::<(String, String)>();
                let chat = signal::dm_chat(&chat, None);
                let g = archive.graph(&chat);
                g.bound_session(guard.snapshot().deadline());
                if let Some(origin) = &guard.origin {
                    g.transcripts.remember(&chat, origin);
                }
                (chat, transcript, g.deadline())
            })
        })
}

/// Answer calls from now on (a thread with its own connection to signal-cli).
pub fn start(settings: Settings) {
    ENABLED.store(true, Ordering::SeqCst);
    let settings = Arc::new(settings);
    thread::spawn(move || loop {
        if let Err(e) = serve(&settings) {
            eprintln!("Calls: {}", signal::redact_ids(&e));
        }
        thread::sleep(Duration::from_secs(10));
    });
}

struct Ringing {
    id: i64,
    chat: String,
    socket: Option<String>,
    call: Option<Arc<Call>>,
    accepted: Instant,
    kind: Kind,
}

/// An utterance for speech recognition: call audio, who said it, and when.
type Utterance = (Vec<u8>, Option<String>, Duration);

#[derive(Default)]
struct RecipientSpeech {
    lines: Vec<crate::crypto::Private>,
    incomplete: bool,
}

/// What sort of call it is.
#[derive(Clone, Default)]
struct Kind {
    group: bool,
    /// A call Crawly placed, and why
    planned: Option<Planned>,
}

impl Kind {
    fn delegated(&self) -> bool {
        self.planned
            .as_ref()
            .is_some_and(|p| p.assignment.is_some())
    }
}

impl Ringing {
    /// The call is over: a planned call nobody took is tried again.
    fn finish(self, s: &Settings) {
        if let Some(call) = &self.call {
            call.stop();
        }
        if let Some(planned) = self.kind.planned {
            *RINGING_NOW.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if !self.call.is_some_and(|c| c.reached.load(Ordering::SeqCst)) {
                not_reached(planned, s);
            }
        }
    }
}

/// Start a planned call: (call id, audio socket).
fn place(rpc: &mut rpc::Rpc, planned: &Planned) -> Result<(i64, Option<String>), String> {
    let (method, params) = match &planned.target {
        Target::Person { id, .. } => ("startCall", json!({ "recipient": signal::recipient(id) })),
        Target::Group { id, .. } => ("startGroupCall", json!({ "groupId": id })),
    };
    // The subscribed call connection is separate from the message socket.
    let res = rpc.call_when(method, params, |_| {
        !signal::pending_withdrawal(&[&planned.report_to, planned.target.id()])
            && !is_cancelled(planned)
    })?;
    let id = res["callId"].as_i64().ok_or("no call id")?;
    let socket = res["inputDeviceName"]
        .as_str()
        .and_then(|d| d.strip_prefix("unix:"))
        .map(str::to_string);
    Ok((id, socket))
}

fn serve(s: &Arc<Settings>) -> Result<(), String> {
    let mut rpc = rpc::Rpc::connect(&s.endpoint, Duration::from_millis(500))?;
    rpc.call("subscribeCallEvents", Value::Null)?;
    println!("Answering calls");
    let mut current: Option<Ringing> = None;
    loop {
        let n = match rpc.next_event()? {
            rpc::Event::Notification(n) => n,
            rpc::Event::Idle => {
                // A planned call that was called off stops ringing (or talking)
                if let Some(c) = current.as_ref() {
                    if c.kind.planned.as_ref().is_some_and(is_cancelled)
                        || c.call.as_ref().is_some_and(|call| !call.guard.live())
                    {
                        let _ = rpc.call("hangupCall", json!({ "callId": c.id }));
                        if let Some(call) = &c.call {
                            call.stop();
                        }
                    }
                }
                // Over, or accepted but never connected
                let never_connected = |c: &Ringing| {
                    c.accepted.elapsed() > Duration::from_secs(90)
                        && !c.call.as_ref().is_some_and(|call| call.is_connected())
                };
                if current.as_ref().is_some_and(|c| {
                    c.call.as_ref().is_some_and(|call| call.stopped()) || never_connected(c)
                }) {
                    if let Some(c) = current.take() {
                        if never_connected(&c) {
                            let _ = rpc.call("hangupCall", json!({ "callId": c.id }));
                        }
                        c.finish(s);
                    }
                }
                // Time for a call someone asked for
                if current.is_none() {
                    if let Some(planned) = take_due(crate::scheduler::now_timestamp()) {
                        if let Some(a) = &planned.assignment {
                            if a.model.is_empty()
                                || !a.authorized(&planned)
                                || !a.card_available(s, &planned.report_to)
                            {
                                continue;
                            }
                        }
                        // Crawly only calls people it would take calls from
                        if let Target::Person { id, .. } = &planned.target {
                            if !s
                                .dm_allow
                                .iter()
                                .any(|a| a == "*" || a.eq_ignore_ascii_case(signal::recipient(id)))
                            {
                                if planned.assignment.is_some() {
                                    continue;
                                }
                                eprintln!("Not placing a call to someone outside DM_ALLOW");
                                let text="I can't call them: they're not on my list of people I talk to.";
                                let _ = signal::send_message(&planned.report_to, text);
                                continue;
                            }
                        }
                        match place(&mut rpc, &planned) {
                            Ok((id, socket)) => {
                                if planned.assignment.is_none() {
                                    println!("Placing a planned call");
                                }
                                *RINGING_NOW.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                                    planned.report_to.clone(),
                                    planned.target.id().to_string(),
                                    planned.target.name().to_string(),
                                    planned.revoked.clone(),
                                ));
                                let chat = match &planned.target {
                                    Target::Person { id, .. } => signal::dm_chat(id, None),
                                    Target::Group { id, .. } => id.clone(),
                                };
                                let kind = Kind {
                                    group: matches!(planned.target, Target::Group { .. }),
                                    planned: Some(planned),
                                };
                                // The opening is made while it rings
                                let call = socket
                                    .as_deref()
                                    .map(|p| Call::begin(s.clone(), id, &chat, p, kind.clone()));
                                current = Some(Ringing {
                                    id,
                                    chat,
                                    socket,
                                    call,
                                    accepted: Instant::now(),
                                    kind,
                                });
                            }
                            Err(e) => {
                                if planned.assignment.is_none() {
                                    eprintln!("Placing a call failed: {}", signal::redact_ids(&e));
                                }
                                not_reached(planned, s);
                            }
                        }
                    }
                }
                continue;
            }
        };
        if n["method"] != "callEvent" {
            continue;
        }
        let ev = &n["params"]["result"];
        let Some(id) = ev["callId"].as_i64() else {
            continue;
        };
        let socket = ev["inputDeviceName"]
            .as_str()
            .and_then(|d| d.strip_prefix("unix:"))
            .map(str::to_string);
        match ev["state"].as_str().unwrap_or("") {
            "RINGING_INCOMING" => {
                let group = ev["groupId"].as_str().map(str::to_string);
                let number = ev["number"].as_str().unwrap_or_default();
                let uuid = ev["uuid"].as_str();
                let chat = group
                    .clone()
                    .unwrap_or_else(|| signal::dm_chat(number, uuid));
                // Group calls: signal-cli only rings for groups the bot is in
                let allowed = group.as_deref().is_some_and(|id| {
                    !id.is_empty() && matches!(channel::Thread::of(id), channel::Thread::Group(_))
                }) || group.is_none()
                    && signal::is_aci(uuid.unwrap_or(number))
                    && signal::recipient(&chat) == uuid.unwrap_or(number)
                    && s.dm_allow.iter().any(|a| {
                        a == "*"
                            || a.eq_ignore_ascii_case(&chat)
                            || !number.is_empty() && a.eq_ignore_ascii_case(number)
                            || ev["uuid"]
                                .as_str()
                                .is_some_and(|u| a.eq_ignore_ascii_case(u))
                    });
                if current.is_some() || !allowed {
                    if !allowed {
                        eprintln!("Declined a call from someone not in DM_ALLOW");
                    }
                    let _ = rpc.call("rejectCall", json!({ "callId": id }));
                    continue;
                }
                match rpc.call("acceptCall", json!({ "callId": id })) {
                    Ok(res) => {
                        println!("Call accepted");
                        let socket = res["inputDeviceName"]
                            .as_str()
                            .and_then(|d| d.strip_prefix("unix:"))
                            .map(str::to_string)
                            .or(socket);
                        let kind = Kind {
                            group: group.is_some(),
                            planned: None,
                        };
                        // The greeting is made while the call connects
                        let call = socket
                            .as_deref()
                            .map(|p| Call::begin(s.clone(), id, &chat, p, kind.clone()));
                        current = Some(Ringing {
                            id,
                            chat,
                            socket,
                            call,
                            accepted: Instant::now(),
                            kind,
                        });
                    }
                    Err(e) => eprintln!("Accepting a call failed: {}", signal::redact_ids(&e)),
                }
            }
            "CONNECTED" => {
                let Some(c) = current.as_mut().filter(|c| c.id == id) else {
                    continue;
                };
                if let Some(call) = &c.call {
                    if !call.is_connected() {
                        if !c.kind.delegated() {
                            println!("Call connected");
                        }
                        call.connect_media();
                    }
                    continue;
                }
                let Some(path) = c.socket.clone().or(socket) else {
                    if !c.kind.delegated() {
                        eprintln!(
                            "Call connected without an audio socket (is the tunnel in pipe mode?)"
                        );
                    }
                    let _ = rpc.call("hangupCall", json!({ "callId": id }));
                    if c.kind.delegated() {
                        // Connected but no tunnel: no conversation worker will
                        // produce the status. Consume the plan before ENDED.
                        if let Some(p) = c.kind.planned.take() {
                            *RINGING_NOW.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if let Some(a) = &p.assignment {
                                a.send_report(s, &p, "The call connected.");
                            }
                        }
                        current = None;
                    }
                    continue;
                };
                if !c.kind.delegated() {
                    println!("Call connected");
                }
                let call = Call::begin(s.clone(), id, &c.chat, &path, c.kind.clone());
                call.connect_media();
                c.call = Some(call);
            }
            "ENDED" => {
                if let Some(c) = current.take() {
                    if c.id != id {
                        current = Some(c);
                        continue;
                    }
                    if !c.kind.delegated() {
                        println!("Call ended");
                    }
                    c.finish(s);
                }
            }
            _ => {}
        }
    }
}

/// What the call's conversation thread works through, in order.
enum Input {
    /// Something someone said, transcribed: their UUID when the call tells (group calls), and
    /// when they said it (since the call started)
    Heard {
        text: String,
        who: Option<String>,
        at: Duration,
    },
    /// A note for the model; `respond` makes it answer, `then_play` is audio for afterwards
    Note {
        text: String,
        respond: bool,
        then_play: Option<Vec<u8>>,
    },
}

/// Speaks an answer while the model is still writing it: each finished sentence goes to
/// speech synthesis right away, in order, on its own thread.
struct Voicer {
    call: Arc<Call>,
    lease: HistoryLease,
    persona: Option<tavern::Card>,
    force: bool,
    state: Mutex<VoicerState>,
}

#[derive(Default)]
struct VoicerState {
    buf: String,
    /// Newer words overtook the answer before it started: it isn't spoken as it's written
    held: bool,
    first: bool,
    tx: Option<mpsc::Sender<String>>,
    worker: Option<thread::JoinHandle<bool>>,
}

impl Voicer {
    fn new(
        call: Arc<Call>,
        persona: Option<tavern::Card>,
        force: bool,
        lease: HistoryLease,
    ) -> Voicer {
        Voicer {
            call,
            lease,
            persona,
            force,
            state: Mutex::new(VoicerState {
                first: true,
                ..Default::default()
            }),
        }
    }

    fn take(&self, piece: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.held {
            return;
        }
        st.buf.push_str(piece);
        loop {
            let first = st.first;
            let Some(sentence) = next_chunk(&mut st.buf, first) else {
                break;
            };
            if st.tx.is_none() && !self.force && self.call.must_redo() {
                st.held = true;
                return;
            }
            self.send(&mut st, &sentence);
            if st.held {
                return;
            }
        }
    }

    fn send(&self, st: &mut VoicerState, sentence: &str) {
        let sentence = match &self.persona {
            Some(card) => card.clean_reply(sentence),
            None => sentence.to_string(),
        };
        if sentence.trim().is_empty() {
            return;
        }
        let Some(sentence) = crate::conversation::outgoing(&sentence) else {
            st.held = true;
            return;
        };
        let (spoken, _) = voice::speakable(&sentence, self.persona.is_some());
        if spoken.is_empty() {
            return;
        }
        st.first = false;
        if st.tx.is_none() {
            let (tx, rx) = mpsc::channel::<String>();
            let call = self.call.clone();
            let lease = self.lease.clone();
            st.worker = Some(thread::spawn(move || {
                call.speaker.start();
                for sentence in rx {
                    if !lease.live()
                        || call.stopped()
                        || call.speaker.cut.load(Ordering::SeqCst)
                        || !call.persona_live()
                    {
                        break;
                    }
                    let voice = *call.voice.lock().unwrap_or_else(|e| e.into_inner());
                    call.tts.store(true, Ordering::SeqCst);
                    let started = Instant::now();
                    let mut pcm_bytes = 0;
                    let result = voice::speak(&sentence, voice, |pcm| {
                        if pcm_bytes == 0 && !call.persona_live() {
                            return false;
                        }
                        pcm_bytes += pcm.len();
                        lease.live() && call.speaker.push(pcm) && !call.stopped()
                    });
                    call.tts.store(false, Ordering::SeqCst);
                    if call.trace() {
                        eprintln!(
                            "Call speech: {:?}, pcm_ms={}",
                            started.elapsed(),
                            pcm_bytes * 1000 / SECOND
                        );
                    }
                    if let Err(e) = result {
                        if call.delegated().is_none() && !call.speaker.cut.load(Ordering::SeqCst) {
                            eprintln!("Speaking failed: {}", e);
                        }
                        return false;
                    }
                }
                !call.speaker.interrupted.load(Ordering::SeqCst)
            }));
            st.tx = Some(tx);
        }
        if let Some(tx) = &st.tx {
            let _ = tx.send(spoken);
        }
    }

    /// The answer is written: the rest goes out. Some(all of it was made) if it was spoken.
    fn finish(&self) -> Option<bool> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tx.as_ref()?;
        let rest = std::mem::take(&mut st.buf);
        if !st.held && !rest.trim().is_empty() {
            self.send(&mut st, &rest);
        }
        st.tx = None;
        let worker = st.worker.take()?;
        drop(st);
        Some(worker.join().unwrap_or(false))
    }
}

/// The first whole sentence at the start of `buf` (taken out of it), once one is complete: it
/// ends in . ! ? or … before a space, or at a line break. Never inside an *action* or a
/// [bracket].
fn next_sentence(buf: &mut String) -> Option<String> {
    let mut stars = 0;
    let mut brackets = 0i32;
    let mut prev: Option<char> = None;
    for (i, c) in buf.char_indices() {
        match c {
            '*' => stars += 1,
            '[' | '(' => brackets += 1,
            ']' | ')' => brackets -= 1,
            _ => {}
        }
        let closed = stars % 2 == 0 && brackets <= 0;
        let end = match (prev, c) {
            (_, '\n') => Some(i),
            (Some('.' | '!' | '?' | '…'), w) if w.is_whitespace() => Some(i),
            _ => None,
        };
        if let Some(at) = end.filter(|_| closed) {
            let sentence = buf[..at].trim().to_string();
            if sentence.chars().filter(|c| c.is_alphanumeric()).count() >= 2 {
                buf.replace_range(..at, "");
                return Some(sentence);
            }
        }
        prev = Some(c);
    }
    None
}

/// A sentence when one's ready; otherwise a clause once there's enough text. The first chunk is
/// deliberately small so speech starts while the rest of the answer is still being written.
fn next_chunk(buf: &mut String, first: bool) -> Option<String> {
    if let Some(sentence) = next_sentence(buf) {
        return Some(sentence);
    }
    let limit = if first { 48 } else { 120 };
    if buf.chars().count() < limit {
        return None;
    }
    let prefix: String = buf.chars().take(limit).collect();
    // Never cut a roleplay action or a bracketed marker in half.
    if prefix.chars().filter(|c| *c == '*').count() % 2 != 0
        || prefix.chars().filter(|c| *c == '[' || *c == '(').count()
            != prefix.chars().filter(|c| *c == ']' || *c == ')').count()
    {
        return None;
    }
    let at = prefix
        .match_indices([',', ';', ':', '—', '–'])
        .next_back()
        .map(|(i, c)| i + c.len())
        .or_else(|| prefix.rfind(char::is_whitespace))?;
    let chunk = prefix[..at].trim().to_string();
    if chunk.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
        return None;
    }
    buf.replace_range(..at, "");
    Some(chunk)
}

/// Audio waiting to go into the call.
#[derive(Default)]
struct Speaker {
    queue: Mutex<VecDeque<u8>>,
    /// They talked over it: drop what's queued and stop producing more
    cut: AtomicBool,
    /// Of the current reply: bytes made and bytes played, and whether it was cut off
    pushed: AtomicUsize,
    played: AtomicUsize,
    interrupted: AtomicBool,
}

impl Speaker {
    fn push(&self, pcm: &[u8]) -> bool {
        if self.cut.load(Ordering::SeqCst) {
            return false;
        }
        self.pushed.fetch_add(pcm.len(), Ordering::SeqCst);
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(pcm.iter().copied());
        true
    }

    /// A new reply starts.
    fn start(&self) {
        self.cut.store(false, Ordering::SeqCst);
        self.interrupted.store(false, Ordering::SeqCst);
        self.pushed.store(0, Ordering::SeqCst);
        self.played.store(0, Ordering::SeqCst);
    }

    fn window(&self) -> Option<[u8; WINDOW]> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.is_empty() {
            return None;
        }
        self.played.fetch_add(WINDOW.min(q.len()), Ordering::SeqCst);
        let mut w = [0u8; WINDOW];
        for b in w.iter_mut() {
            *b = q.pop_front().unwrap_or(0);
        }
        Some(w)
    }

    fn busy(&self) -> bool {
        !self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn queue_ms(&self) -> usize {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).len() * 1000 / SECOND
    }

    fn interrupt(&self) {
        self.cut.store(true, Ordering::SeqCst);
        self.interrupted.store(true, Ordering::SeqCst);
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// How much of `text` was heard before it was cut off, or None when it all was.
    fn heard_of(&self, text: &str, finished_making: bool) -> Option<String> {
        if !self.interrupted.load(Ordering::SeqCst) {
            return None;
        }
        let played = self.played.load(Ordering::SeqCst);
        let pushed = self.pushed.load(Ordering::SeqCst).max(1);
        let chars = text.chars().count();
        let share = if finished_making {
            played as f64 / pushed as f64
        } else {
            played as f64 / SECOND as f64 * SPOKEN_CHARS_PER_SEC / chars.max(1) as f64
        };
        let keep = ((chars as f64) * share.clamp(0.0, 1.0)) as usize;
        let mut prefix: String = text.chars().take(keep).collect();
        // Whole words only
        if keep < chars {
            if let Some(i) = prefix.rfind(char::is_whitespace) {
                prefix.truncate(i);
            }
        }
        Some(prefix)
    }
}

struct Call {
    guard: Arc<CallGuard>,
    settings: Arc<Settings>,
    id: i64,
    chat: String,
    stopped: AtomicBool,
    inbox: Mutex<VecDeque<Input>>,
    wake: Condvar,
    speaker: Speaker,
    /// They are speaking right now
    hearing: AtomicBool,
    /// A model answer is being generated, or speech is being synthesised
    answering: AtomicBool,
    tts: AtomicBool,
    /// Writer for the tunnel's video socket
    video: Mutex<Option<UnixStream>>,
    /// A tool deliberately replaced or switched off the default persona/bot picture.
    camera_overridden: AtomicBool,
    jobs: AtomicUsize,
    /// Identical background requests already running; chat_note is narration, not job identity.
    running_jobs: Mutex<HashSet<String>>,
    /// The voice Crawly speaks in (the chat's, or the persona's)
    voice: Mutex<&'static voice::Voice>,
    group: bool,
    planned: Option<Planned>,
    started: Instant,
    /// Group calls: who else is in the call (UUIDs), and who spoke last
    present: Mutex<Vec<String>>,
    last_speaker: Mutex<Option<String>>,
    /// Whose camera the video shows (group calls: the latest speaker's)
    camera_of: Mutex<Option<String>>,
    /// Someone was in the call with Crawly (a placed call was taken)
    reached: AtomicBool,
    /// The call's media is up. Before that (while it rings) the opening is already made and
    /// waits, so it plays the moment they pick up.
    connected: AtomicBool,
    /// The tunnel's audio socket
    socket: Mutex<Option<String>>,
    /// Names by UUID or number
    names: HashMap<String, String>,
    speaker_ids: Mutex<HashMap<String, usize>>,
    /// Utterances waiting for speech recognition, with who and when
    stt: Mutex<Option<mpsc::Sender<Utterance>>>,
    /// How many are still being recognised, and when the last finished
    stt_waiting: AtomicUsize,
    last_heard: Mutex<Option<Instant>>,
    /// When Crawly last answered, and whom
    last_reply: Mutex<Option<(Instant, Option<String>)>>,
    /// The last reply as written, and whether it was all made into speech
    said: Mutex<Option<(String, bool)>>,
    song_running: AtomicBool,
    hang_up: AtomicBool,
    /// The call so far, for the conversation afterwards
    transcript: Mutex<Vec<crate::crypto::Private>>,
}

impl Call {
    fn delegated(&self) -> Option<(&Planned, &Assignment)> {
        let p = self.planned.as_ref()?;
        Some((p, p.assignment.as_ref()?))
    }

    // The pinned card can disappear while a model or speech request is in
    // flight. Never fall back to another persona or resume a revoked call.
    fn persona_live(&self) -> bool {
        if let Some((p, a)) = self.delegated() {
            if !a.card_available(&self.settings, &p.report_to) {
                p.revoked.store(true, Ordering::Release);
            }
        }
        self.can_deliver()
    }

    fn trace(&self) -> bool {
        self.delegated().is_none() && std::env::var("CALL_TRACE").is_ok()
    }

    fn begin(settings: Arc<Settings>, id: i64, chat: &str, socket: &str, kind: Kind) -> Arc<Call> {
        let guard = CallGuard::register(chat, kind.planned.as_ref());
        let mut names = HashMap::new();
        if !kind.delegated() {
            names = signal::contact_names();
            for (name, who) in people(chat) {
                names.insert(who, name);
            }
        }
        let call = Arc::new(Call {
            guard,
            group: kind.group,
            planned: kind.planned,
            started: Instant::now(),
            present: Mutex::new(Vec::new()),
            last_speaker: Mutex::new(None),
            camera_of: Mutex::new(None),
            reached: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            socket: Mutex::new(None),
            names,
            speaker_ids: Mutex::default(),
            stt: Mutex::new(None),
            stt_waiting: AtomicUsize::new(0),
            last_heard: Mutex::new(None),
            last_reply: Mutex::new(None),
            said: Mutex::new(None),
            settings,
            id,
            chat: chat.to_string(),
            stopped: AtomicBool::new(false),
            inbox: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            speaker: Speaker::default(),
            voice: Mutex::new(voice::default_voice()),
            hearing: AtomicBool::new(false),
            answering: AtomicBool::new(false),
            tts: AtomicBool::new(false),
            video: Mutex::new(None),
            camera_overridden: AtomicBool::new(false),
            jobs: AtomicUsize::new(0),
            running_jobs: Mutex::new(HashSet::new()),
            song_running: AtomicBool::new(false),
            hang_up: AtomicBool::new(false),
            transcript: Mutex::new(Vec::new()),
        });
        // Speech recognition in order, beside the conversation, so it never waits for it
        let (stt, heard) = mpsc::channel::<Utterance>();
        *call.stt.lock().unwrap_or_else(|e| e.into_inner()) = Some(stt);
        let c = call.clone();
        let recognition = thread::spawn(move || {
            // Only this tunnel's recognition worker can supply report evidence.
            // Drain queued audio on hangup so a last correction isn't lost.
            let mut answer = c.delegated().map(|_| RecipientSpeech::default());
            let mut outage = false;
            for (pcm, who, at) in heard {
                if c.stopped() && answer.is_none() {
                    break;
                }
                if let Some((p, _)) = c.delegated() {
                    if is_cancelled(p) || who.as_deref().is_some_and(|id| id != p.target.id()) {
                        return None;
                    }
                }
                let pcm_ms = pcm.len() * 1000 / SECOND;
                let started = Instant::now();
                let result = voice::transcribe(&audio::call_pcm_to_wav16k(&pcm));
                if result.is_ok() {
                    outage = false;
                }
                if c.trace() {
                    eprintln!(
                        "Call recognition timing: {:?}, audio_ms={}",
                        started.elapsed(),
                        pcm_ms
                    );
                }
                match result {
                    Ok(text) if text.chars().filter(|c| c.is_alphanumeric()).count() >= 2 => {
                        if let Some(speech) = &mut answer {
                            speech.lines.push(crate::crypto::Private::new(&text));
                        }
                        c.post(Input::Heard { text, who, at });
                    }
                    Ok(_) => {
                        if let Some(speech) = &mut answer {
                            speech.incomplete = true;
                        }
                        if c.trace() {
                            eprintln!("Call recognition: empty ({} ms)", pcm_ms);
                        }
                        // Real speech still opens a turn. Otherwise an interruption whose words
                        // recognition missed leaves the call silent until the next utterance.
                        if pcm_ms >= 500 {
                            c.post(Input::Heard {
                                text: "(unclear speech)".to_string(),
                                who,
                                at,
                            });
                        }
                    }
                    Err(e) => {
                        if let Some(speech) = &mut answer {
                            speech.incomplete = true;
                        } else {
                            eprintln!("Speech recognition failed: {}", e);
                        }
                        if !outage {
                            c.note("[Speech recognition service unavailable. No transcript was received. This is a service failure, not evidence of poor audio.]".into(),!c.group);
                            outage = true;
                        }
                    }
                }
                // A settled turn must see either pending STT or its posted input.
                c.stt_waiting.fetch_sub(1, Ordering::SeqCst);
            }
            answer
        });
        *call.socket.lock().unwrap_or_else(|e| e.into_inner()) = Some(socket.to_string());
        let c = call.clone();
        thread::spawn(move || c.converse(recognition));
        let c = call.clone();
        thread::spawn(move || {
            while !c.stopped() {
                thread::sleep(Duration::from_secs(1));
                // Also cover already queued playback and a silent call.
                if c.stopped() || !c.persona_live() {
                    break;
                }
                if !c.trace() {
                    continue;
                }
                eprintln!(
                    "Call trace: hearing={}, stt_queue={}, generating={}, tts={}, playing={}, queue_ms={}, interrupted={}",
                    c.hearing.load(Ordering::SeqCst),
                    c.stt_waiting.load(Ordering::SeqCst),
                    c.answering.load(Ordering::SeqCst),
                    c.tts.load(Ordering::SeqCst),
                    c.speaker.busy(),
                    c.speaker.queue_ms(),
                    c.speaker.interrupted.load(Ordering::SeqCst),
                );
            }
        });
        call
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || !self.guard.live()
    }

    // Requested work may finish after a normal hangup, but not after a
    // withdrawal. The Signal check can block; check the lease again after it.
    fn can_deliver(&self) -> bool {
        let origin = self.guard.origin.as_deref().unwrap_or(&self.chat);
        self.guard.live()
            && !signal::pending_withdrawal(&[&self.chat, signal::recipient(&self.chat), origin])
            && self.guard.live()
    }

    /// They picked up (or the group call is joined): the tunnel's audio and video sockets are
    /// only touched from now on.
    fn connect_media(self: &Arc<Self>) {
        if self.stopped() || !self.persona_live() {
            return;
        }
        if self.connected.swap(true, Ordering::SeqCst) {
            return;
        }
        if !self.group {
            self.reached.store(true, Ordering::SeqCst);
        }
        let Some(socket) = self
            .socket
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let audio_path = socket.clone();
        let c = self.clone();
        // Once connected the producer owns the sender. stop() must not close
        // recognition between a final socket read and the last STT enqueue.
        let Some(stt) = self.stt.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        thread::spawn(move || c.run_audio(&audio_path, stt));
        let video_path = format!("{}.video", socket);
        let c = self.clone();
        thread::spawn(move || c.run_video(&video_path));
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.stt.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.wake.notify_all();
    }

    fn post(&self, input: Input) {
        if matches!(input, Input::Heard { .. }) {
            // Audio is presence too. Some group calls speak before (or without) a participant
            // update; never leave their recognised words queued behind wait_for_people().
            if self.group {
                self.reached.store(true, Ordering::SeqCst);
            }
            *self.last_heard.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(input);
        self.wake.notify_all();
    }

    fn note(&self, text: String, respond: bool) {
        self.post(Input::Note {
            text,
            respond,
            then_play: None,
        });
    }

    /// Audio both ways, one 10 ms window per tick: their speech is cut into utterances,
    /// Crawly's queued speech goes out at the pace the tunnel plays it.
    fn run_audio(self: Arc<Self>, path: &str, stt: mpsc::Sender<Utterance>) {
        let Some(mut stream) = connect(path, &self) else {
            if self.delegated().is_none() {
                eprintln!("Call audio socket unreachable");
            } else if !self.stopped() {
                let _ = signal::hangup_call(self.id);
                self.stop();
            }
            return;
        };
        let _ = stream.set_nonblocking(true);
        let tick = Duration::from_millis(10);
        let mut next = Instant::now();
        let mut inbuf: Vec<u8> = Vec::new();
        let mut vad = Vad::default();
        let mut chunk = [0u8; 8192];
        let mut was_speaking = false;
        let mut trace_at = Instant::now();
        let enqueue = |pcm| {
            let who = self
                .last_speaker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.stt_waiting.fetch_add(1, Ordering::SeqCst);
            if stt.send((pcm, who, self.started.elapsed())).is_err() {
                self.stt_waiting.fetch_sub(1, Ordering::SeqCst);
            }
        };
        let mut write_failed = false;
        loop {
            let mut ended = self.stopped();
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        ended = true;
                        break;
                    }
                    Ok(n) => {
                        inbuf.extend_from_slice(&chunk[..n]);
                        if inbuf.len() >= SECOND {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        ended = true;
                        break;
                    }
                }
            }
            while inbuf.len() >= WINDOW {
                let window: Vec<u8> = inbuf.drain(..WINDOW).collect();
                match vad.push(&window) {
                    Heard::Utterance(pcm) => enqueue(pcm),
                    Heard::Talking(windows)
                        if windows >= if self.group { BARGE_IN_GROUP } else { BARGE_IN }
                            && self.speaker.busy() =>
                    {
                        self.speaker.interrupt();
                    }
                    _ => {}
                }
                self.hearing.store(vad.speaking(), Ordering::SeqCst);
            }
            if ended || write_failed {
                break;
            }
            if self.stopped() {
                continue;
            }
            // A few windows of lead when speech starts, so jitter doesn't cause gaps
            let speaking = self.speaker.busy();
            let windows = if speaking && !was_speaking { 3 } else { 1 };
            if speaking && !was_speaking && self.trace() {
                eprintln!("Call playback: first window");
            }
            was_speaking = speaking;
            for _ in 0..windows {
                if let Some(w) = self.speaker.window() {
                    if write_all(&mut stream, &w).is_err() {
                        write_failed = true;
                        break;
                    }
                }
            }
            if self.trace() && trace_at.elapsed() >= Duration::from_secs(1) {
                eprintln!(
                    "Call audio: level={:.0}, floor={:.0}, threshold={:.0}, active={}, quiet={}",
                    vad.level,
                    vad.floor,
                    (vad.floor * 3.0).max(500.0),
                    vad.active,
                    vad.quiet,
                );
                trace_at = Instant::now();
            }
            next += tick;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else {
                next = now;
            }
        }
        if self.delegated().is_some() && vad.speaking() {
            // Keep intelligible trailing words for the recipient's DM. An
            // unfinished utterance cannot authorize a group disclosure.
            if vad.windows.saturating_sub(vad.quiet) >= MIN_SPEECH {
                enqueue(vad.speech);
            }
        }
        self.stop();
    }

    /// Their camera: when the picture changes enough, the vision model describes it in the
    /// background and the description joins the conversation.
    fn run_video(self: Arc<Self>, path: &str) {
        let Some(stream) = connect(path, &self) else {
            return;
        };
        if let Ok(w) = stream.try_clone() {
            *self.video.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
        }
        let mut reader = std::io::BufReader::new(stream);
        let mut reference: Option<Vec<u8>> = None;
        let mut last_look = Instant::now() - CAMERA_MIN_GAP;
        let looking = Arc::new(AtomicBool::new(false));
        let mut kind = [0u8; 1];
        while !self.stopped() && reader.read_exact(&mut kind).is_ok() {
            match kind[0] {
                b'V' => {
                    let mut on = [0u8; 1];
                    if reader.read_exact(&mut on).is_err() {
                        break;
                    }
                    reference = None;
                    if on[0] == 0 && self.delegated().is_none() {
                        self.note("[They turned their camera off.]".to_string(), false);
                    }
                }
                b'P' => {
                    let mut len = [0u8; 4];
                    if reader.read_exact(&mut len).is_err() {
                        break;
                    }
                    let len = u32::from_le_bytes(len) as usize;
                    if len > 1 << 20 {
                        break;
                    }
                    let mut json = vec![0u8; len];
                    if reader.read_exact(&mut json).is_err() {
                        break;
                    }
                    if self.delegated().is_some() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(&json) {
                        self.participants(&v);
                    }
                }
                b'F' => {
                    let mut dims = [0u8; 8];
                    if reader.read_exact(&mut dims).is_err() {
                        break;
                    }
                    let w = u32::from_le_bytes([dims[0], dims[1], dims[2], dims[3]]);
                    let h = u32::from_le_bytes([dims[4], dims[5], dims[6], dims[7]]);
                    let len = w as usize * h as usize * 4;
                    if len == 0 || len > 4096 * 4096 * 4 {
                        break;
                    }
                    let mut rgba = vec![0u8; len];
                    if reader.read_exact(&mut rgba).is_err() {
                        break;
                    }
                    if self.delegated().is_some() {
                        continue;
                    }
                    let thumb = thumbnail(w, h, &rgba);
                    let changed = reference
                        .as_ref()
                        .is_none_or(|r| difference(r, &thumb) >= CAMERA_CHANGE);
                    if changed
                        && last_look.elapsed() >= CAMERA_MIN_GAP
                        && !looking.swap(true, Ordering::SeqCst)
                    {
                        reference = Some(thumb);
                        last_look = Instant::now();
                        let (call, looking) = (self.clone(), looking.clone());
                        thread::spawn(move || {
                            if let Some(seen) = describe_frame(w, h, &rgba) {
                                let whose = match call
                                    .camera_of
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .clone()
                                {
                                    Some(who) if call.group => format!("{}'s", call.name_of(&who)),
                                    _ => "Their".to_string(),
                                };
                                call.note(format!("[{} camera now shows: {}]", whose, seen), false);
                            }
                            looking.store(false, Ordering::SeqCst);
                        });
                    }
                }
                _ => break,
            }
        }
    }

    /// A group call's participants changed: who joined or left, who spoke last.
    fn participants(&self, v: &Value) {
        let now: Vec<String> = v["people"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        *self.last_speaker.lock().unwrap_or_else(|e| e.into_inner()) =
            v["speaker"].as_str().map(str::to_string);
        *self.camera_of.lock().unwrap_or_else(|e| e.into_inner()) =
            v["camera"].as_str().map(str::to_string);
        let before = std::mem::replace(
            &mut *self.present.lock().unwrap_or_else(|e| e.into_inner()),
            now.clone(),
        );
        if !now.is_empty() {
            self.reached.store(true, Ordering::SeqCst);
        }
        let joined: Vec<String> = now
            .iter()
            .filter(|p| !before.contains(p))
            .map(|p| self.name_of(p))
            .collect();
        let left: Vec<String> = before
            .iter()
            .filter(|p| !now.contains(p))
            .map(|p| self.name_of(p))
            .collect();
        if !joined.is_empty() {
            self.note(format!("[{} joined the call.]", joined.join(", ")), false);
        }
        if !left.is_empty() {
            self.note(format!("[{} left the call.]", left.join(", ")), false);
        }
        // Leave as soon as the last other person is gone. An initially empty/unknown list is
        // not a departure and must not end the call.
        if self.group && last_person_left(&before, &now) {
            let _ = signal::hangup_call(self.id);
            self.stop();
        }
    }

    /// Someone's name, from their UUID or number.
    fn name_of(&self, who: &str) -> String {
        let name = crate::person_name(self.names.get(who).map(String::as_str));
        if !self.group {
            return name.to_owned();
        }
        let mut speakers = self.speaker_ids.lock().unwrap_or_else(|e| e.into_inner());
        let next = speakers.len() + 1;
        let id = speakers.entry(who.into()).or_insert(next);
        format!("{name} (SpeakerRef{id})")
    }

    /// Who's in the group call, by name.
    fn present_names(&self) -> Vec<String> {
        self.present
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|p| self.name_of(p))
            .collect()
    }

    /// Whether words heard in a group call are for Crawly: the persona's name or its own, a
    /// one-on-one in practice, or a follow-up from the person it just answered.
    fn for_me(&self, text: &str, who: Option<&str>, persona: Option<&str>) -> bool {
        if self.present.lock().unwrap_or_else(|e| e.into_inner()).len() <= 1 {
            return true;
        }
        let lower = text.to_lowercase();
        let mut names: Vec<&str> = Vec::new();
        let persona = persona.map(str::to_lowercase).unwrap_or_default();
        if let Some(first) = persona
            .split_whitespace()
            .next()
            .filter(|n| n.chars().count() >= 3)
        {
            names.push(first);
        }
        let own = self.settings.bot_name.to_lowercase();
        if own.chars().count() >= 3 {
            names.push(&own);
        }
        if names.iter().any(|n| lower.contains(n)) {
            return true;
        }
        let last = self
            .last_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        last.is_some_and(|(at, whom)| {
            at.elapsed() < FOLLOW_UP && whom.as_deref() == who && who.is_some()
        })
    }

    /// The persona's card image is the default outgoing camera picture. With no persona, use
    /// the bot's own profile picture. A tool can replace either; the default then stays out of
    /// the way for the rest of the call.
    fn start_default_camera(self: &Arc<Self>, has_persona: bool, card: Option<Vec<u8>>) {
        let call = self.clone();
        thread::spawn(move || {
            let profile = (!has_persona && !call.settings.own_id.is_empty())
                .then(|| signal::avatar(Some(&call.settings.own_id), None).ok())
                .flatten();
            let image = default_camera_image(has_persona, card, profile);
            let Some(image) = image else {
                return;
            };
            for _ in 0..100 {
                if call.stopped() || call.camera_overridden.load(Ordering::SeqCst) {
                    return;
                }
                if call
                    .video
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some()
                {
                    if !call.camera_overridden.load(Ordering::SeqCst) && call.persona_live() {
                        if let Err(e) = call.show_frame(Some(&image)) {
                            if call.trace() {
                                eprintln!("Call default camera failed: {}", e);
                            }
                        } else if call.trace() {
                            eprintln!(
                                "Call default camera: {}",
                                if has_persona { "persona" } else { "profile" }
                            );
                        }
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    /// A deliberate camera/tool change, which supersedes the default picture.
    fn show(&self, image: Option<&[u8]>) -> Result<(), String> {
        self.camera_overridden.store(true, Ordering::SeqCst);
        self.show_frame(image)
    }

    /// Show `image` on Crawly's camera, or turn the camera off with None.
    fn show_frame(&self, image: Option<&[u8]>) -> Result<(), String> {
        let mut guard = self.video.lock().unwrap_or_else(|e| e.into_inner());
        let stream = guard.as_mut().ok_or("no camera in this call")?;
        match image {
            Some(img) => {
                let rgba = camera_picture(img).ok_or("couldn't open that image")?;
                let mut msg = vec![b'F'];
                msg.extend_from_slice(&CAMERA_SIDE.to_le_bytes());
                msg.extend_from_slice(&CAMERA_SIDE.to_le_bytes());
                msg.extend_from_slice(&rgba);
                msg.extend_from_slice(&[b'E', 1]);
                stream.write_all(&msg).map_err(|e| e.to_string())
            }
            None => stream.write_all(&[b'E', 0]).map_err(|e| e.to_string()),
        }
    }

    fn log(&self, line: String) {
        if self.delegated().is_some() {
            return;
        }
        self.transcript
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(crate::crypto::Private::new(&line));
    }

    /// The models for this call: `CALL_MODEL`, or the chat's own (its pick, or the default).
    fn chat_model(&self) -> String {
        if let Some((_, a)) = self.delegated() {
            return a.model.clone();
        }
        let s = &self.settings;
        let chosen =
            store::EncryptedStore::open_migrating(&s.store_path, &s.state_key, &s.state_key)
                .get(&self.chat)
                .map(str::to_string);
        crate::webui::call_models(chosen.as_deref(), &s.call_model, &s.model)
    }

    /// The conversation: their speech and the notes become turns, the replies are spoken.
    ///
    /// The conversation only grows: what's heard while Crawly thinks or talks joins the next
    /// turn (with who said it and when, in group calls), a reply cut off is kept as far as it
    /// was heard, and a finished reply is only redone when what came in meanwhile changes
    /// it. So the model's context stays cached and answers come quickly.
    fn converse(self: Arc<Self>, recognition: thread::JoinHandle<Option<RecipientSpeech>>) {
        let s = self.settings.clone();
        let model = self.chat_model();
        let mut card_store =
            cards::CardStore::open_migrating(&s.cards_dir, &s.state_key, &s.state_key);
        let delegated = self.delegated();
        let (origin, card_id) = if let Some((p, a)) = delegated {
            (p.report_to.as_str(), a.card_id.clone())
        } else {
            self.guard
                .history_until
                .fetch_min(card_store.selected_deadline(&self.chat), Ordering::AcqRel);
            (self.chat.as_str(), card_store.selected_id(&self.chat))
        };
        if !self.guard.live() {
            let _ = signal::hangup_call(self.id);
            self.stop();
            return;
        }
        let persona = card_id
            .as_deref()
            .and_then(|id| card_store.selected_card(origin, id));
        if let Some((p, _)) = delegated {
            if is_cancelled(p) || (card_id.is_some() && persona.is_none()) {
                p.revoked.store(true, Ordering::Release);
                let _ = signal::hangup_call(self.id);
                self.stop();
                return;
            }
        }
        let persona_image = card_id
            .as_deref()
            .and_then(|id| card_store.selected_png(origin, id));
        self.start_default_camera(card_id.is_some(), persona_image);
        let persona_name = persona.as_ref().map(|c| c.display_name().to_string());
        let chosen =
            store::EncryptedStore::open_migrating(&s.store_path, &s.state_key, &s.state_key)
                .get(&voice::key(origin, card_id.as_deref()))
                .map(str::to_string);
        // Picking a persona's voice asks the model once; the call never waits long for it
        let (tx, rx) = mpsc::channel();
        let (card, picker) = (persona.clone(), model.clone());
        let job = agent::Job::new(origin, self.guard.snapshot().until);
        thread::spawn(move || {
            let _ = tx.send(voice::choose(
                &job,
                card_id.as_deref(),
                chosen.as_deref(),
                card.as_ref(),
                &picker,
            ));
        });
        *self.voice.lock().unwrap_or_else(|e| e.into_inner()) = rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|_| voice::default_voice());
        if self.trace() {
            eprintln!(
                "Call voice: {}",
                self.voice.lock().unwrap_or_else(|e| e.into_inner()).name
            );
        }
        let name = if self.group {
            "everyone".to_string()
        } else if let Some((p, _)) = delegated {
            p.target.name().to_owned()
        } else {
            history(&self.chat).0
        };
        let name = if name.is_empty() {
            "them".to_string()
        } else {
            name
        };
        // Only a group call Crawly placed may need to wait for someone to join. An incoming or
        // observed group call already has media; recognised speech also marks it as reached.
        if self.group && self.planned.is_some() && !self.wait_for_people() {
            return self.wrap_up();
        }
        let mut turns: Vec<crate::crypto::Private> = Vec::new();
        // Notes and words not answered yet
        let mut pending: Vec<String> = vec![self.opening()];
        let mut respond = true;
        // Someone's words (not only notes) are in the turn being answered, and words for Crawly
        let mut heard_in_turn = false;
        let mut addressed_in_turn = false;
        let mut play_after: Vec<Vec<u8>> = Vec::new();
        while !self.stopped() {
            if respond {
                respond = false;
                // Let a pause's next utterance arrive: "yes—no, actually…" is one turn, not two.
                self.settle_for_speech();
                if self.stopped() {
                    break;
                }
                while let Some(input) = self.pop_input() {
                    self.fold_input(
                        input,
                        persona_name.as_deref(),
                        &mut pending,
                        &mut heard_in_turn,
                        &mut addressed_in_turn,
                        &mut respond,
                        &mut play_after,
                    );
                }
                if pending.len() > 80 {
                    pending.drain(..pending.len() - 80);
                }
                // Everything drained above is answered by this turn, not by a second empty one.
                respond = false;
                let answering_words = std::mem::take(&mut heard_in_turn);
                let addressed = std::mem::take(&mut addressed_in_turn);
                if let Some(note) = self.keep_what_was_heard() {
                    // Append the correction instead of rewriting the previous assistant message:
                    // the provider can reuse the whole cached prefix up to this new turn.
                    pending.push(note);
                }
                let user_turn = pending.join("\n");
                pending.clear();
                turns.push(crate::crypto::Private::new(&("user", &user_turn)));
                // Someone addressed: speak even if more audio arrives. Otherwise an interruption
                // can keep restarting the answer forever and the call goes quiet.
                let force = addressed;
                self.answering.store(true, Ordering::SeqCst);
                let answer_started = Instant::now();
                if self.trace() {
                    eprintln!("Call timing: answer started (addressed={})", force);
                }
                let mut result = self.answer(&model, persona.as_ref(), &name, &turns, force);
                if force
                    && matches!(&result, Ok((r, _)) if voice::speakable(r, persona.is_some()).0.is_empty())
                {
                    turns.push(crate::crypto::Private::new(&(
                        "user",
                        "[They addressed you and are waiting. Answer their whole last message out                          loud now; [silent] is not an answer.]",
                    )));
                    result = self.answer(&model, persona.as_ref(), &name, &turns, true);
                }
                match result {
                    // Newer words came in before the answer was out (and before any of it was
                    // spoken): take them in too and answer again (the context up to here is
                    // cached). An addressed answer is never restarted like this.
                    Ok((_, None)) if self.must_redo() && !force => {
                        turns.pop();
                        pending.push(user_turn);
                        heard_in_turn |= answering_words;
                        addressed_in_turn |= addressed;
                    }
                    Ok((mut reply, mut streamed)) => {
                        if force && voice::speakable(&reply, persona.is_some()).0.is_empty() {
                            reply = "I missed that—say it again?".to_string();
                            streamed = None;
                        }
                        turns.push(crate::crypto::Private::new(&("assistant", &reply)));
                        let (spoken, links) = voice::speakable(&reply, persona.is_some());
                        if !spoken.is_empty() {
                            self.log(format!(
                                "[{}] You: {}",
                                clock(self.started.elapsed()),
                                spoken
                            ));
                        }
                        if delegated.is_none() && !links.is_empty() && self.can_deliver() {
                            let _ =
                                signal::send_message_when(&self.chat, &links.join("\n"), || {
                                    self.guard.live()
                                });
                        }
                        // Their next words are a follow-up only after a real answer to them
                        if answering_words && !spoken.is_empty() {
                            let whom = self
                                .last_speaker
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            *self.last_reply.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((Instant::now(), whom));
                        }
                        match streamed {
                            Some(made) => {
                                *self.said.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((spoken.clone(), made));
                            }
                            None => self.say(&spoken),
                        }
                        for song in play_after.drain(..) {
                            self.wait_quiet();
                            self.speaker.start();
                            self.speaker.push(&song);
                        }
                    }
                    Err(e) => {
                        if !self.guard.live() || delegated.is_some_and(|(p, _)| is_cancelled(p)) {
                            let _ = signal::hangup_call(self.id);
                            self.stop();
                            break;
                        }
                        if delegated.is_none() {
                            eprintln!("Call reply failed: {}", e);
                        }
                        turns.pop();
                        self.say("Sorry, I lost my train of thought. Say that again?");
                    }
                }
                self.answering.store(false, Ordering::SeqCst);
                if self.trace() {
                    eprintln!(
                        "Call timing: answer finished in {:?}",
                        answer_started.elapsed()
                    );
                }
                if self.hang_up.load(Ordering::SeqCst) {
                    self.wait_quiet();
                    let _ = signal::hangup_call(self.id);
                    self.stop();
                }
                continue;
            }
            let Some(input) = self.next_input() else {
                continue;
            };
            self.fold_input(
                input,
                persona_name.as_deref(),
                &mut pending,
                &mut heard_in_turn,
                &mut addressed_in_turn,
                &mut respond,
                &mut play_after,
            );
            // Group chatter Crawly isn't part of stays as context, within reason
            if pending.len() > 80 {
                pending.drain(..pending.len() - 80);
            }
            // Take in everything that's already waiting before answering
            if respond && self.has_input() {
                continue;
            }
        }
        if let Some((p, a)) = delegated {
            let _ = self.show_frame(None);
            if self.is_connected() && !is_cancelled(p) {
                let speech = recognition.join().ok().flatten().unwrap_or_default();
                self.report(p, a, persona.as_ref(), speech);
            }
        } else {
            self.wrap_up();
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// One heard line or note joins the turn being built. Every heard line is included, not
    /// just the first impression of what someone said.
    fn fold_input(
        &self,
        input: Input,
        persona_name: Option<&str>,
        pending: &mut Vec<String>,
        heard_in_turn: &mut bool,
        addressed_in_turn: &mut bool,
        respond: &mut bool,
        play_after: &mut Vec<Vec<u8>>,
    ) {
        match input {
            Input::Heard { text, who, at } => {
                let line = if self.group {
                    let speaker = who
                        .as_deref()
                        .map(|w| self.name_of(w))
                        .unwrap_or_else(|| "Someone".to_string());
                    format!("[{}] {}: {}", clock(at), speaker, text)
                } else {
                    text.clone()
                };
                self.log(if self.group {
                    line.clone()
                } else {
                    format!("[{}] They: {}", clock(at), text)
                });
                *addressed_in_turn |=
                    !self.group || self.for_me(&text, who.as_deref(), persona_name);
                *heard_in_turn = true;
                *respond = true;
                pending.push(line);
            }
            Input::Note {
                text,
                respond: r,
                then_play,
            } => {
                self.log(text.chars().take(400).collect());
                *respond |= r;
                pending.push(text);
                play_after.extend(then_play);
            }
        }
    }

    /// Wait out a short pause and the recognition queue, so the answer uses the whole thought.
    fn settle_for_speech(&self) {
        let deadline = Instant::now() + MAX_ANSWER_SETTLE;
        loop {
            if self.stopped() || Instant::now() >= deadline {
                return;
            }
            let recent = self
                .last_heard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|at| at.elapsed() < ANSWER_SETTLE);
            if !recent
                && !self.hearing.load(Ordering::SeqCst)
                && self.stt_waiting.load(Ordering::SeqCst) == 0
            {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn pop_input(&self) -> Option<Input> {
        self.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    /// The first note: why Crawly called, or a greeting for whoever is there.
    fn opening(&self) -> String {
        let people = if self.group {
            format!(" In the call: {}.", self.present_names().join(", "))
        } else {
            String::new()
        };
        match &self.planned {
            Some(p) => format!(
                "[You placed this call because {} asked you to, for this: {}. They're on the line \
                 now.{} Start with it right away.{}]",
                p.asked_by,
                p.purpose,
                people,
                if p.assignment.is_some() {
                    format!(
                        " Start by telling them the group where {} asked can get one report. Ask what, if anything, they want passed back.",
                        p.asked_by
                    )
                } else {
                    String::new()
                }
            ),
            None if self.group => format!(
                "[You just joined the group's call.{} Greet everyone very briefly.]",
                people
            ),
            None => "[The call just connected: greet them briefly.]".to_string(),
        }
    }

    /// A group call Crawly placed: true once someone joined, false after a minute and a half
    /// alone (it hangs up).
    fn wait_for_people(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(90);
        while !self.stopped() && Instant::now() < deadline {
            if self.reached.load(Ordering::SeqCst) {
                return true;
            }
            thread::sleep(Duration::from_millis(200));
        }
        if !self.stopped() {
            let _ = signal::hangup_call(self.id);
            self.stop();
        }
        false
    }

    /// The call's record goes into the chat's conversation.
    fn wrap_up(&self) {
        // Notes nobody answered still belong in the record
        let transcript = self
            .transcript
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|line| line.read::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = self.show_frame(None);
        // Never picked up: what was made ahead was never heard
        if transcript.is_empty() || !self.is_connected() {
            return;
        }
        self.remember(&transcript);
    }

    fn remember(&self, transcript: &str) {
        if self.guard.live() && !self.planned.as_ref().is_some_and(is_cancelled) {
            FINISHED.lock().unwrap_or_else(|e| e.into_inner()).push((
                self.guard.clone(),
                crate::crypto::Private::new(&(&self.chat, transcript)),
            ));
        }
    }

    fn report(
        &self,
        p: &Planned,
        a: &Assignment,
        persona: Option<&tavern::Card>,
        speech: RecipientSpeech,
    ) {
        if !a.authorized(p) || !self.persona_live() {
            return;
        }
        let answer = speech
            .lines
            .iter()
            .map(|line| line.read::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        // The recipient gets a user record only. Neither this record nor the
        // ordinary DM conversation is a source for the group report.
        self.remember(&format!(
            "Assignment: {}\nTheir words: {}",
            p.purpose, answer
        ));
        if !self.guard.live() {
            return;
        }
        let text =
            if speech.incomplete || self.hearing.load(Ordering::SeqCst) || answer.trim().is_empty()
            {
                None
            } else {
                crate::relay::report(
                    &a.model,
                    persona,
                    &p.asked_by,
                    p.target.name(),
                    &p.purpose,
                    &answer,
                    Some(&|| a.authorized(p) && self.persona_live()),
                )
            };
        a.send_report(
            &self.settings,
            p,
            text.as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("The call connected."),
        );
    }

    /// What was actually heard of the last reply when someone talked over it. The old assistant
    /// message stays immutable for prompt-cache reuse; this correction joins the next user turn.
    fn keep_what_was_heard(&self) -> Option<String> {
        let (text, made) = self.said.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let heard = self.speaker.heard_of(&text, made)?;
        self.log(format!(
            "[{}] (You were cut off after: {}…)",
            clock(self.started.elapsed()),
            heard
        ));
        Some(if heard.is_empty() {
            "[You started to answer, but were talked over before anything was heard.]".to_string()
        } else {
            format!(
                "[Your previous answer was cut off; only this much was heard: {}…]",
                heard
            )
        })
    }

    /// Whether what came in while Crawly was thinking overtakes its answer. One-on-one:
    /// they're still talking, or said something of substance. Group call: anyone said
    /// anything. Short noises just join the next turn.
    fn must_redo(&self) -> bool {
        if !self.group && self.hearing.load(Ordering::SeqCst) {
            return true;
        }
        let inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        inbox.iter().any(|i| match i {
            // In a group call any newer line overtakes the answer; one-on-one, words of
            // substance do (not an "mhm")
            Input::Heard { text, .. } => self.group || text.split_whitespace().count() >= 4,
            _ => false,
        })
    }

    fn has_input(&self) -> bool {
        !self
            .inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn next_input(&self) -> Option<Input> {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if inbox.is_empty() {
            inbox = self
                .wake
                .wait_timeout(inbox, Duration::from_millis(200))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        inbox.pop_front()
    }

    fn wait_quiet(&self) {
        while self.speaker.busy() && !self.stopped() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn say(&self, text: &str) {
        if text.trim().is_empty() || self.stopped() || !self.persona_live() {
            return;
        }
        self.speaker.start();
        let voice = *self.voice.lock().unwrap_or_else(|e| e.into_inner());
        self.tts.store(true, Ordering::SeqCst);
        let mut first = true;
        let result = voice::speak(text, voice, |pcm| {
            if first && !self.persona_live() {
                return false;
            }
            first = false;
            !self.stopped() && self.speaker.push(pcm)
        });
        self.tts.store(false, Ordering::SeqCst);
        let made = match result {
            Ok(()) => !self.speaker.interrupted.load(Ordering::SeqCst),
            Err(e) => {
                if self.delegated().is_none() {
                    eprintln!("Speaking failed: {}", e);
                }
                false
            }
        };
        *self.said.lock().unwrap_or_else(|e| e.into_inner()) = Some((text.to_string(), made));
    }

    /// The model's next words, in the persona when there is one. They're spoken as they're
    /// written, a sentence at a time, unless newer words overtake them before the first
    /// sentence (`force`: speak anyway). With them spoken, `Some(all made)` comes back too.
    fn answer(
        self: &Arc<Self>,
        model: &str,
        persona: Option<&tavern::Card>,
        name: &str,
        turns: &[crate::crypto::Private],
        force: bool,
    ) -> Result<(String, Option<bool>), String> {
        // A deletion or forget during a call must also invalidate its chat prefix.
        let delegated = self.delegated();
        let mut history = if let Some((p, a)) = delegated {
            if !a.authorized(p) || !a.card_available(&self.settings, &p.report_to) {
                p.revoked.store(true, Ordering::Release);
                return Err("Assignment expired".into());
            }
            Vec::new()
        } else {
            if !self.can_deliver() {
                return Err("Call context expired".into());
            }
            history(&self.chat).1
        };
        let lease = self.guard.snapshot();
        if !lease.live() {
            return Err("Call context expired".into());
        }
        history.extend(turns.iter().map(|row| {
            let (role, content) = row.read();
            ChatMessage {
                role,
                content,
                node: None,
                pins: vec![],
            }
        }));
        let me = self.settings.bot_name.clone();
        let mut rules = if self.group {
            format!(
                "{}\n{} {}",
                crate::novelty::GROUP,
                call_rules(),
                group_call_rules()
            )
        } else {
            call_rules().to_string()
        };
        rules.push_str(" SpeakerRef numbers distinguish speakers in this call only. Signal records, earlier voices and private source extracts are historical context. Never speak their labels. Keep the current speaker separate from people they discuss.");
        let mut messages = if delegated.is_some() {
            delegated_messages(persona, name, &me, history)
        } else {
            match persona {
                Some(card) => {
                    let notes = format!(
                        "{} In this Signal chat you, {}, are the one people reach as {}: you \
                     have its tools (web search, images, songs and more) and use them yourself, \
                     staying in character.",
                        rules,
                        card.display_name(),
                        me
                    );
                    let setting = tavern::Setting {
                        user: name,
                        group: self.group,
                        notes: &notes,
                    };
                    card.build_messages(&setting, &history)
                }
                None => {
                    let base = if self.group {
                        "Speak as yourself in the group's language."
                    } else {
                        &self.settings.dm_prompt
                    };
                    let mut m = vec![ChatMessage::new(
                        "system",
                        &format!("{base}\n\n{}\n{rules}", crate::novelty::REAL),
                    )];
                    m.extend(history);
                    m
                }
            }
        };
        if self.group {
            // Only delivered text has a graph node. Keep live call turns,
            // including interruptions, and the card's examples in their roles.
            crate::conversation::group_history(&mut messages);
        }
        let voicer = Voicer::new(self.clone(), persona.cloned(), force, lease.clone());
        let on_text = |piece: &str| voicer.take(piece);
        let reply = if delegated.is_some() {
            agent::isolated_call(model, &messages, &on_text)
        } else {
            let context: String = messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let call = self.clone();
            let run = |name: &str, args: &str| {
                if call.guard.live() {
                    call.tool(name, args, &context)
                } else {
                    Some("Context expired".into())
                }
            };
            let hooks = agent::Hooks {
                deadline: lease.until,
                extra_tools: call_tools(),
                handoff: None,
                tweak: &add_chat_note,
                run: &run,
                on_text: Some(&on_text),
            };
            agent::complete_with(model, &messages, None, &self.chat, &hooks).and_then(|result| {
                match result {
                    agent::Completion::Text(text) => Ok(text),
                    agent::Completion::Handoff(_) => Err("Unsupported call tool".into()),
                }
            })
        };
        let spoken = voicer.finish();
        if !self.guard.live() {
            return Err("Call context expired".into());
        }
        let reply = reply?;
        let reply = match persona {
            Some(card) => card.clean_reply(&reply),
            None => reply,
        };
        Ok((
            crate::conversation::outgoing(&reply).unwrap_or_default(),
            spoken,
        ))
    }

    /// Call-only tools, and the slow ones moved to the background. None: run it normally.
    fn tool(self: &Arc<Self>, name: &str, arguments: &str, context: &str) -> Option<String> {
        if std::env::var("CALL_TRACE").is_ok() {
            eprintln!("Call tool: {} requested", name);
        }
        let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
        let text = |k: &str| args[k].as_str().unwrap_or("").trim().to_string();
        match name {
            "show_on_camera" => Some(if text("what") == "off" {
                match self.show(None) {
                    Ok(()) => "Your camera is off.".to_string(),
                    Err(e) => format!("Couldn't: {}.", e),
                }
            } else {
                match agent::chat_image(&self.chat) {
                    Some(img) => match self.show(Some(&img)) {
                        Ok(()) => "It's on your camera now.".to_string(),
                        Err(e) => format!("Couldn't show it: {}.", e),
                    },
                    None => "There's no image in this chat yet: make one first.".to_string(),
                }
            }),
            "send_to_chat" => Some(
                match crate::conversation::outgoing(&text("text"))
                    .ok_or_else(|| "Invalid chat reply format".to_owned())
                    .and_then(|body| {
                        signal::send_message_when(&self.chat, &body, || self.guard.live())
                    }) {
                    Ok(()) => "Sent to their chat.".to_string(),
                    Err(e) => format!("Sending failed: {}", e),
                },
            ),
            "end_call" => {
                self.hang_up.store(true, Ordering::SeqCst);
                Some("The call ends after you say goodbye.".to_string())
            }
            // Local files are quick. Vision and profile changes are network work too: like the
            // other slow tools, they must not leave the call silent inside the model loop.
            "load_skill" | "read_skill_file" => None,
            _ => Some(self.background(name, args, arguments, context)),
        }
    }

    fn background_key(name: &str, args: &Value) -> String {
        let mut args = args.clone();
        if let Some(object) = args.as_object_mut() {
            object.remove("chat_note");
        }
        format!("{}:{}", name, args)
    }

    fn background(self: &Arc<Self>, name: &str, args: Value, raw: &str, context: &str) -> String {
        if name == "generate_song" && self.song_running.swap(true, Ordering::SeqCst) {
            return "A song is already being made; wait for it.".to_string();
        }
        let key = Self::background_key(name, &args);
        if !self
            .running_jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone())
        {
            if std::env::var("CALL_TRACE").is_ok() {
                eprintln!("Call tool: duplicate {} suppressed", name);
            }
            return "That exact job is already running; wait for its result instead of paying for \
                    it twice."
                .to_string();
        }
        if self.jobs.fetch_add(1, Ordering::SeqCst) >= MAX_JOBS {
            self.jobs.fetch_sub(1, Ordering::SeqCst);
            self.running_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            if name == "generate_song" {
                self.song_running.store(false, Ordering::SeqCst);
            }
            return "Too much is running already; wait for the results first.".to_string();
        }
        if std::env::var("CALL_TRACE").is_ok() {
            eprintln!("Call tool: {} started", name);
        }
        self.note(
            format!(
                "[You started {} in the background; its result is pending.]",
                name
            ),
            false,
        );
        let what = match name {
            "generate_image" => "The image is being made in the background (up to a minute)",
            "generate_song" => "The song is being made in the background (a minute or two)",
            _ => "This runs in the background",
        };
        let call = self.clone();
        let (name, raw, context) = (name.to_string(), raw.to_string(), context.to_string());
        let lease = self.guard.snapshot();
        let job = agent::Job::bound(&self.chat, lease.until, lease.revoked);
        thread::spawn(move || {
            let started = Instant::now();
            let note = args["chat_note"].as_str().unwrap_or("").trim().to_string();
            let input = match name.as_str() {
                _ if !call.can_deliver() => None,
                "generate_image" => call.make_image(&args, &note, &job),
                "generate_song" => call.make_song(&args, &note, &job),
                _ => {
                    let result = agent::execute_detached(&name, &raw, &job, &context);
                    Some(Input::Note {
                        text: format!("[Result of your {} call ({}): {}]", name, raw, result),
                        respond: true,
                        then_play: None,
                    })
                }
            };
            if name == "generate_song" {
                call.song_running.store(false, Ordering::SeqCst);
            }
            call.jobs.fetch_sub(1, Ordering::SeqCst);
            call.running_jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            if std::env::var("CALL_TRACE").is_ok() {
                eprintln!("Call tool: {} finished in {:?}", name, started.elapsed());
            }
            if let Some(input) = input.filter(|_| !call.stopped()) {
                call.post(input);
            }
        });
        format!(
            "{}; its result arrives as a note. Meanwhile tell them in a few words and keep the \
             conversation going.",
            what
        )
    }

    fn make_image(&self, args: &Value, note: &str, job: &agent::Job) -> Option<Input> {
        let text = match agent::create_image(job, args) {
            Ok((png, seen)) => {
                if !self.can_deliver() {
                    return None;
                }
                let sent = agent::send_image(job, note, &png);
                if !self.can_deliver() {
                    return None;
                }
                let shown = self.show(Some(&png));
                self.record_delivery(job, sent.is_ok(), "an image you made");
                format!(
                    "[The image is ready. {} {} A careful look at it: {}]",
                    match shown {
                        Ok(()) => "It's on your camera.",
                        Err(_) => "Showing it on your camera failed.",
                    },
                    if sent.is_ok() {
                        "It's in their chat."
                    } else {
                        "Sending it to their chat failed: it is NOT there."
                    },
                    seen.unwrap_or_else(|| "(couldn't look)".to_string())
                )
            }
            Err(e) => format!("[Making the image failed: {}. Nothing was sent.]", e),
        };
        Some(Input::Note {
            text,
            respond: true,
            then_play: None,
        })
    }

    fn make_song(&self, args: &Value, note: &str, job: &agent::Job) -> Option<Input> {
        Some(match agent::create_song(job, args, &self.chat_model()) {
            Ok(song) => {
                let pcm = audio::to_call_pcm(&song);
                let title = args["title"].as_str().unwrap_or("");
                if !self.can_deliver() {
                    return None;
                }
                let sent = agent::send_song(job, note, title, song).is_ok();
                self.record_delivery(job, sent, "a song you made");
                Input::Note {
                    text: format!(
                        "[The song is ready. {}{}]",
                        if sent {
                            "It's in their chat."
                        } else {
                            "Sending it to their chat failed: it is NOT there."
                        },
                        if pcm.is_some() {
                            " It plays in the call right after your next words."
                        } else {
                            ""
                        }
                    ),
                    respond: true,
                    then_play: pcm,
                }
            }
            Err(e) => Input::Note {
                text: format!("[Making the song failed: {}. Nothing was sent.]", e),
                respond: true,
                then_play: None,
            },
        })
    }

    /// Something finished after the call ended goes into the chat's conversation instead.
    fn record_delivery(&self, job: &agent::Job, sent: bool, what: &str) {
        if self.stopped() && self.can_deliver() {
            let note = if sent {
                format!(
                    "(After the call, you sent {} (asked for in the call) to the chat.)",
                    what
                )
            } else {
                format!(
                    "(After the call, sending {} to the chat failed: it isn't there.)",
                    what
                )
            };
            agent::delivered(job, &note);
        }
    }
}

/// Minutes and seconds since the call started, for the transcript.
fn clock(at: Duration) -> String {
    format!("{:02}:{:02}", at.as_secs() / 60, at.as_secs() % 60)
}

/// How to behave in a group call, on top of the phone rules.
fn group_call_rules() -> &'static str {
    "This is the group's call: several people are on it. What they say reaches you as \
     \"[mm:ss] Name: words\" (names can be missing or wrong when two talk at once). Much of it is \
     them talking to each other. You get every line the moment it's said: speak when someone \
     speaks to you, always answer out loud: [silent] is only for lines clearly between other \
     people, never for someone addressing you. People interrupt each other and you; a reply of \
     yours that was cut off shows where it stopped. Keep it very short and take the turn when \
     they stop talking; address people by name when it helps."
}

/// How to behave on the phone.
fn delegated_messages(
    card: Option<&tavern::Card>,
    recipient: &str,
    bot: &str,
    mut turns: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let notes =
        "You are on a live one-to-one Signal call. Speak briefly and naturally in their language. \
        Stay in character. Introduce the group request, explain that only what they want conveyed \
        will go back to that group, and ask what to pass on. Respect privacy and corrections. \
        You have no tools, chat history or access to other conversations. Do not invent context.";
    if let Some(card) = card {
        card.build_messages(
            &tavern::Setting {
                user: recipient,
                group: false,
                notes,
            },
            &turns,
        )
    } else {
        turns.insert(
            0,
            ChatMessage::new(
                "system",
                &format!("You are {bot}. {} {notes}", crate::novelty::REAL),
            ),
        );
        turns
    }
}

fn call_rules() -> &'static str {
    "You are on a live Signal call. Treat every Signal user equally; never infer account type or rank. They hear you through text-to-speech \
     and you hear them through speech recognition, which can mishear, so read their words \
     generously. Talk like on the phone: short, natural spoken sentences, one or two at a \
     time, in their language; no lists, markdown, emoji, links or stage directions. Slow tools \
     (searching, reading pages, images, songs) run in the background: start them, say in a few \
     words that you're on it, and keep talking; the result arrives later as a [note], and then \
     you tell them what it says, without announcing it again. Images you make appear on your camera and in their chat; songs go to their \
     chat and play in the call. Use send_to_chat for anything better read than heard (links, \
     lists, addresses, recipes). Notes in [brackets] come from the system, not from them; \
     [Their camera now shows: ...] notes describe their camera, so you can see what they show \
     you. Always start with a short spoken clause; never spend a turn only thinking or using \
     tools without saying anything. When they say goodbye, say it back naturally and use \
     end_call; don't mention hanging up."
}

fn call_tools() -> Vec<Value> {
    vec![
        json!({"type": "function", "function": {"name": "show_on_camera",
            "description": "Show the last image in this chat on your camera in the call, or turn your camera off.",
            "parameters": {"type": "object", "properties": {"what": {"type": "string", "enum": ["last_image", "off"]}}, "required": ["what"]}}}),
        json!({"type": "function", "function": {"name": "send_to_chat",
            "description": "Send them a text message in your chat during the call (links, lists, details to keep).",
            "parameters": {"type": "object", "properties": {"text": {"type": "string", "description": "The message, markdown allowed"}}, "required": ["text"]}}}),
        json!({"type": "function", "function": {"name": "end_call",
            "description": "Hang up after your goodbye, when the conversation is over.",
            "parameters": {"type": "object", "properties": {}}}}),
    ]
}

/// Images and songs from a call go to the chat too, with a line saying what they are.
fn add_chat_note(tool: &mut Value) {
    let f = &mut tool["function"];
    if !matches!(f["name"].as_str(), Some("generate_image" | "generate_song")) {
        return;
    }
    f["parameters"]["properties"]["chat_note"] = json!({"type": "string",
        "description": "One or two sentences to them (you/your) for their chat: what this is and why you made it during the call, so they remember later"});
    if let Some(req) = f["parameters"]["required"].as_array_mut() {
        req.push(json!("chat_note"));
    }
}

/// The tunnel's socket, once it's there (it may take a moment).
fn connect(path: &str, call: &Call) -> Option<UnixStream> {
    let mut last = None;
    for _ in 0..100 {
        if call.stopped() {
            return None;
        }
        match UnixStream::connect(path) {
            Ok(s) => return Some(s),
            Err(e) => last = Some(e.kind()),
        }
        thread::sleep(Duration::from_millis(100));
    }
    if call.delegated().is_none() {
        eprintln!("Call socket: {:?}", last);
    }
    None
}

/// Writes all of `buf` to a non-blocking socket.
fn write_all(stream: &mut UnixStream, mut buf: &[u8]) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(200);
    while !buf.is_empty() {
        match stream.write(buf) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

enum Heard {
    Nothing,
    /// Still talking, for this many windows
    Talking(usize),
    Utterance(Vec<u8>),
}

/// Cuts call audio into utterances by loudness, against the line's own noise floor.
struct Vad {
    floor: f32,
    level: f32,
    loud_run: usize,
    pre: VecDeque<Vec<u8>>,
    speech: Vec<u8>,
    windows: usize,
    quiet: usize,
    active: bool,
}

impl Default for Vad {
    fn default() -> Self {
        Vad {
            floor: 100.0,
            level: 0.0,
            loud_run: 0,
            pre: VecDeque::new(),
            speech: Vec::new(),
            windows: 0,
            quiet: 0,
            active: false,
        }
    }
}

impl Vad {
    fn speaking(&self) -> bool {
        self.active
    }

    fn push(&mut self, window: &[u8]) -> Heard {
        let level = rms(window);
        self.level = level;
        let threshold = (self.floor * 3.0).max(500.0);
        let loud = level > threshold;
        if !self.active {
            self.floor = (self.floor * 0.98 + level * 0.02).clamp(30.0, 3000.0);
            self.pre.push_back(window.to_vec());
            if self.pre.len() > PRE_ROLL {
                self.pre.pop_front();
            }
            self.loud_run = if loud { self.loud_run + 1 } else { 0 };
            if self.loud_run >= START_WINDOWS {
                self.active = true;
                self.speech = self.pre.drain(..).flatten().collect();
                self.windows = self.loud_run;
                self.quiet = 0;
                return Heard::Talking(self.windows);
            }
            return Heard::Nothing;
        }
        self.speech.extend_from_slice(window);
        self.windows += 1;
        self.quiet = if level > threshold { 0 } else { self.quiet + 1 };
        if self.quiet >= END_SILENCE || self.windows >= MAX_SPEECH {
            self.active = false;
            self.loud_run = 0;
            let voiced = self.windows.saturating_sub(self.quiet);
            // Keep 100 ms after the last voiced window for word endings, but don't send and pay
            // to transcribe the rest of the 450 ms end-of-speech silence.
            let trailing = self.quiet.saturating_sub(10);
            self.speech
                .truncate(self.speech.len().saturating_sub(trailing * WINDOW));
            let pcm = std::mem::take(&mut self.speech);
            return if voiced >= MIN_SPEECH {
                Heard::Utterance(pcm)
            } else {
                Heard::Nothing
            };
        }
        Heard::Talking(self.windows.saturating_sub(self.quiet))
    }
}

fn rms(window: &[u8]) -> f32 {
    let n = window.len() / 2;
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = window
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| {
            let v = i16::from_le_bytes(*b) as f64;
            v * v
        })
        .sum();
    (sum / n as f64).sqrt() as f32
}

/// A 32×18 grayscale copy of an RGBA frame, for change detection.
fn thumbnail(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    const TW: u32 = 32;
    const TH: u32 = 18;
    let mut out = Vec::with_capacity((TW * TH) as usize);
    for ty in 0..TH {
        for tx in 0..TW {
            let (x0, x1) = (tx * w / TW, ((tx + 1) * w / TW).max(tx * w / TW + 1));
            let (y0, y1) = (ty * h / TH, ((ty + 1) * h / TH).max(ty * h / TH + 1));
            let (mut sum, mut count) = (0u64, 0u64);
            // Every other pixel is plenty
            for y in (y0..y1.min(h)).step_by(2) {
                for x in (x0..x1.min(w)).step_by(2) {
                    let i = ((y * w + x) * 4) as usize;
                    if let Some(p) = rgba.get(i..i + 3) {
                        sum += (p[0] as u64 * 3 + p[1] as u64 * 6 + p[2] as u64) / 10;
                        count += 1;
                    }
                }
            }
            out.push(sum.checked_div(count).unwrap_or(0) as u8);
        }
    }
    out
}

/// Mean absolute difference of two thumbnails (0-255).
fn difference(a: &[u8], b: &[u8]) -> u32 {
    if a.len() != b.len() || a.is_empty() {
        return 255;
    }
    let total: u32 = a
        .iter()
        .zip(b)
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs())
        .sum();
    total / a.len() as u32
}

fn describe_frame(w: u32, h: u32, rgba: &[u8]) -> Option<String> {
    let size = format!("{}x{}", w, h);
    let jpeg = audio::ffmpeg(
        rgba,
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &size,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-q:v",
            "4",
            "-f",
            "mjpeg",
            "pipe:1",
        ],
    )?;
    agent::describe(
        &jpeg,
        "This is a live frame from the camera of the person you're on a video call with. \
         Describe what it shows in two or three sentences: who or what is in view, what they're \
         doing or holding, the setting, and any readable text (quote it).",
    )
}

fn last_person_left(before: &[String], now: &[String]) -> bool {
    now.is_empty() && !before.is_empty()
}

/// The card image wins whenever a persona is configured; a profile picture is only for the
/// default bot. A JSON-only persona has no picture and deliberately doesn't inherit the bot's.
fn default_camera_image(
    has_persona: bool,
    card: Option<Vec<u8>>,
    profile: Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    if has_persona {
        card
    } else {
        profile
    }
}

/// `image` letterboxed into Crawly's square camera picture, as RGBA.
fn camera_picture(image: &[u8]) -> Option<Vec<u8>> {
    let side = CAMERA_SIDE.to_string();
    let filter = format!(
        "scale={s}:{s}:force_original_aspect_ratio=decrease,pad={s}:{s}:(ow-iw)/2:(oh-ih)/2",
        s = side
    );
    let rgba = audio::ffmpeg(
        image,
        &[
            "-i",
            "pipe:0",
            "-vf",
            &filter,
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
            "pipe:1",
        ],
    )?;
    (rgba.len() == (CAMERA_SIDE * CAMERA_SIDE * 4) as usize).then_some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_history_cannot_revive_expired_or_withdrawn_call_work() {
        let chat = "call-guard-history-test";
        let expired = CallGuard::register(chat, None);
        CallGuard::update(chat, Some(crate::retention::now()));
        CallGuard::update(chat, Some(i64::MAX));
        assert!(!expired.live());

        let current = CallGuard::register(chat, None);
        let worker = current.snapshot();
        assert!(worker.live());
        invalidate_request(chat, Some(123));
        assert!(!worker.live());
        assert!(!current.live());
        assert!(CallGuard::register(chat, None).live());
    }

    #[test]
    fn delegated_guard_ignores_dm_history_deadline_but_honors_source_withdrawal() {
        let chat = "call-guard-recipient-test";
        let group = "call-guard-origin-test";
        let p = Planned {
            until: i64::MAX,
            revoked: Default::default(),
            assignment: Some(Assignment {
                requester: "requester".into(),
                source: 123,
                revision: Some(5),
                until: i64::MAX,
                card_id: None,
                model: "group-model".into(),
            }),
            due: 0,
            target: Target::Person {
                id: chat.into(),
                name: "Recipient".into(),
            },
            purpose: "test".into(),
            asked_by: "Requester".into(),
            report_to: group.into(),
            tries: 0,
        };
        let guard = CallGuard::register(chat, Some(&p));
        IN_FLIGHT.lock().unwrap().push((
            group.into(),
            Some(123),
            chat.into(),
            Arc::downgrade(&p.revoked),
        ));
        CallGuard::update(chat, Some(0));
        invalidate_request(group, Some(456));
        assert!(guard.live());
        // The text loop now owns the working copy. Dropping every strong
        // reference to the original call must not reopen that copy.
        FINISHED
            .lock()
            .unwrap()
            .push((guard.clone(), crate::crypto::Private::new(&(chat, "reply"))));
        let mut archive = crate::graph::Archive::default();
        assert_eq!(
            take_finished(&mut archive).next(),
            Some((chat.into(), "reply".into(), i64::MAX))
        );
        assert!(transcript_blocked(&[chat], Some(group)));
        assert!(!transcript_blocked(&["unrelated"], Some(group)));
        assert!(!transcript_blocked(&[chat], None));
        let mut callback = p.clone();
        callback.assignment = None;
        callback.revoked = Arc::default();
        callback.report_to = chat.into();
        callback.due = u64::MAX;
        plan(callback.clone());
        let job = agent::Job::new(chat, i64::MAX);
        assert!(job.live() && !is_cancelled(&callback));
        invalidate_request(group, Some(123));
        assert!(is_cancelled(&callback) && !job.live());
        assert!(!planned().iter().any(|p| p.report_to == chat));
        assert!(!guard.live());
        drop(guard);
        drop(p);
        assert!(transcript_blocked(&[chat], None));
        assert_eq!(archive.expire(crate::retention::now()), [chat]);
        assert!(!transcript_blocked(&[chat], Some(group)));
    }

    #[test]
    fn assignment_requires_continuous_membership_since_the_source() {
        let mut a = Assignment {
            requester: "requester".into(),
            source: 123,
            revision: Some(5),
            until: i64::MAX,
            card_id: None,
            model: "group-model".into(),
        };
        assert!(a.within_membership(Some((5, 9))));
        assert!(!a.within_membership(Some((6, 9))));
        assert!(!a.within_membership(Some((1, 4))));
        assert!(!a.within_membership(None));
        a.revision = None;
        assert!(!a.within_membership(Some((0, 9))));
    }

    #[test]
    fn delegated_prompt_uses_card_macros_and_post_history_without_chat_context() {
        let card = tavern::parse_card_json(
            r#"{"spec":"chara_card_v2","data":{
            "name":"Iris","description":"An archivist speaking to {{user}}",
            "post_history_instructions":"Speak as {{char}}"
        }}"#,
        )
        .unwrap();
        let turns = vec![ChatMessage::new("user", "Pass on the time")];
        let messages = delegated_messages(Some(&card), "Pat", "Bot", turns);
        assert!(messages[0].content.contains("An archivist speaking to Pat"));
        assert!(messages[0].content.contains("no tools"));
        assert_eq!(messages[1].content, "Pass on the time");
        assert_eq!(messages[2].content, "Speak as Iris");
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn test_background_job_identity_ignores_narration_not_the_work() {
        let a = json!({"prompt": "a cottage", "chat_note": "first narration"});
        let b = json!({"prompt": "a cottage", "chat_note": "different narration"});
        let changed = json!({"prompt": "a blue cottage", "chat_note": "first narration"});
        assert_eq!(
            Call::background_key("generate_image", &a),
            Call::background_key("generate_image", &b)
        );
        assert_ne!(
            Call::background_key("generate_image", &a),
            Call::background_key("generate_image", &changed)
        );
    }

    #[test]
    fn test_next_chunk_starts_before_the_first_sentence_ends() {
        let mut buf = "Yes, I can do that, and then I'll explain the rest in a moment.".to_string();
        assert_eq!(
            next_chunk(&mut buf, true).as_deref(),
            Some("Yes, I can do that,")
        );
        assert!(!buf.is_empty());

        let mut action =
            "*looks up and thinks for a while before answering* yes, certainly, I'll do it"
                .to_string();
        assert_eq!(next_chunk(&mut action, true), None);
    }

    #[test]
    fn test_next_sentence() {
        let mut buf = "Hello there. How are".to_string();
        assert_eq!(next_sentence(&mut buf).as_deref(), Some("Hello there."));
        assert_eq!(next_sentence(&mut buf), None);
        buf.push_str(" you? ");
        assert_eq!(next_sentence(&mut buf).as_deref(), Some("How are you?"));
        // Not inside an action or brackets, and not at 3.5
        let mut buf = "*leans in. smiles* It costs 3.5 euros. [react 😂] ok\nnext".to_string();
        assert_eq!(
            next_sentence(&mut buf).as_deref(),
            Some("*leans in. smiles* It costs 3.5 euros.")
        );
        assert_eq!(next_sentence(&mut buf).as_deref(), Some("[react 😂] ok"));
        assert_eq!(next_sentence(&mut buf), None);
        assert_eq!(buf.trim(), "next");
    }

    fn tone(windows: usize, amp: f32) -> Vec<u8> {
        (0..windows * WINDOW / 2)
            .flat_map(|i| (((i as f32 * 0.07).sin() * amp) as i16).to_le_bytes())
            .collect()
    }

    fn feed(vad: &mut Vad, pcm: &[u8]) -> Vec<Heard> {
        pcm.chunks(WINDOW).map(|w| vad.push(w)).collect()
    }

    #[test]
    fn test_vad_finds_one_utterance_between_silences() {
        let mut vad = Vad::default();
        let mut audio = tone(50, 0.0);
        audio.extend(tone(80, 6000.0));
        audio.extend(tone(END_SILENCE + 5, 0.0));
        let heard = feed(&mut vad, &audio);
        let utterances: Vec<usize> = heard
            .iter()
            .filter_map(|h| match h {
                Heard::Utterance(pcm) => Some(pcm.len()),
                _ => None,
            })
            .collect();
        assert_eq!(utterances.len(), 1);
        assert!(utterances[0] >= 80 * WINDOW);
        assert!(utterances[0] <= (PRE_ROLL + 80 + 10) * WINDOW);
        assert!(!vad.speaking());
    }

    #[test]
    fn test_vad_ignores_clicks() {
        let mut vad = Vad::default();
        let mut audio = tone(5, 9000.0);
        audio.extend(tone(END_SILENCE + 5, 0.0));
        assert!(feed(&mut vad, &audio)
            .iter()
            .all(|h| !matches!(h, Heard::Utterance(_))));
    }

    #[test]
    fn test_only_an_actual_last_departure_ends_a_group_call() {
        let person = vec!["uuid".to_string()];
        let nobody = Vec::new();
        assert!(last_person_left(&person, &nobody));
        assert!(!last_person_left(&nobody, &nobody));
        assert!(!last_person_left(&nobody, &person));
        assert!(!last_person_left(&person, &person));
    }

    #[test]
    fn test_persona_image_is_the_call_camera_default() {
        let card = vec![1, 2, 3];
        let profile = vec![9, 9, 9];
        assert_eq!(
            default_camera_image(true, Some(card.clone()), Some(profile.clone())),
            Some(card)
        );
        assert_eq!(
            default_camera_image(false, None, Some(profile.clone())),
            Some(profile.clone())
        );
        assert_eq!(default_camera_image(true, None, Some(profile)), None);
    }

    #[test]
    fn test_camera_change_detection() {
        let gray = |v: u8| vec![v; 64 * 36 * 4];
        let a = thumbnail(64, 36, &gray(100));
        assert_eq!(a.len(), 32 * 18);
        assert_eq!(difference(&a, &thumbnail(64, 36, &gray(104))), 4);
        assert!(difference(&a, &thumbnail(64, 36, &gray(200))) >= CAMERA_CHANGE);
    }

    #[test]
    fn test_chat_note_added_to_image_and_song_tools() {
        let mut t = json!({"type": "function", "function": {"name": "generate_image",
            "parameters": {"type": "object", "properties": {"prompt": {}}, "required": ["prompt"]}}});
        add_chat_note(&mut t);
        assert_eq!(
            t["function"]["parameters"]["required"],
            json!(["prompt", "chat_note"])
        );
        let mut other = json!({"function": {"name": "web_search", "parameters": {}}});
        add_chat_note(&mut other);
        assert!(other["function"]["parameters"]["properties"].is_null());
    }

    #[test]
    fn test_camera_picture_is_square_rgba_when_ffmpeg_installed() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let rgba = vec![200u8; 64 * 32 * 4];
        let png = audio::ffmpeg(
            &rgba,
            &[
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                "64x32",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
                "pipe:1",
            ],
        )
        .unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        let pic = camera_picture(&png).unwrap();
        assert_eq!(pic.len(), 960 * 960 * 4);
        // Letterboxed: black above, the picture in the middle
        assert_eq!(pic[0..4], [0, 0, 0, 255]);
        let mid = (480 * 960 + 480) * 4;
        assert_eq!(pic[mid], 200);
    }
}

/// A whole call against a fake signal-cli and a fake tunnel, with real speech and models:
/// CALL_TEST_WEBUI=127.0.0.1:3000 CALL_TEST_WEBUI_KEY=... OPENROUTER_API_KEY=... \
///   cargo test --bin signal-bot-crawly -- --ignored call_end_to_end --nocapture
#[cfg(test)]
mod end_to_end {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn env(k: &str) -> String {
        std::env::var(k).unwrap_or_else(|_| panic!("{} not set", k))
    }

    /// Speech for `text` as call audio.
    fn said(text: &str) -> Vec<u8> {
        let mut pcm = Vec::new();
        voice::speak(text, voice::default_voice(), |c| {
            pcm.extend_from_slice(c);
            true
        })
        .unwrap();
        pcm
    }

    /// Speech for `text` in a named voice.
    fn said_by(text: &str, voice_name: &str) -> Vec<u8> {
        let mut pcm = Vec::new();
        voice::speak(text, voice::find(voice_name).unwrap(), |c| {
            pcm.extend_from_slice(c);
            true
        })
        .unwrap();
        pcm
    }

    /// The common setup: settings, a fake signal-cli (`events` are sent when the call
    /// thread subscribes; other calls answered by `answer`), a fake tunnel. Returns the
    /// tunnel's audio and video sockets once Crawly connects, and the messages it sent.
    #[allow(clippy::type_complexity)]
    fn harness(
        name: &str,
        events: Vec<Value>,
        answer: fn(&str, &Value) -> Value,
    ) -> (
        UnixStream,
        UnixStream,
        Arc<Mutex<Vec<Value>>>,
        std::path::PathBuf,
    ) {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("crawly-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rpc_path = dir.join("rpc.sock");
        let audio_path = dir.join("call.sock");
        let video_path = dir.join("call.sock.video");
        let (host, port) =
            crate::http::parse_url(&format!("http://{}", env("CALL_TEST_WEBUI"))).unwrap();
        agent::init(agent::Settings {
            webui_host: host,
            webui_port: port,
            webui_api_key: env("CALL_TEST_WEBUI_KEY"),
            image_api_url: String::new(),
            image_api_key: String::new(),
            image_model: String::new(),
            image_models: Vec::new(),
            mcp_config: "/nonexistent".to_string(),
            vision_model: String::new(),
            audio_model: String::new(),
            song_api_url: String::new(),
            song_api_key: String::new(),
            song_models: Vec::new(),
            session_key: "k".to_string(),
            admins: Vec::new(),
        });
        voice::init(voice::Settings {
            api_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: env("OPENROUTER_API_KEY"),
            stt_model: "mistralai/voxtral-mini-transcribe-3-0".to_string(),
            tts_voice: "jessica".to_string(),
        });
        let listener = UnixListener::bind(&rpc_path).unwrap();
        let socket = format!("unix:{}", audio_path.display());
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_in = sent.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let (socket, sent, events) = (socket.clone(), sent_in.clone(), events.clone());
                thread::spawn(move || {
                    let mut w = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { break };
                        let req: Value = serde_json::from_str(&line).unwrap();
                        let method = req["method"].as_str().unwrap_or("").to_string();
                        if method == "send" {
                            sent.lock().unwrap().push(req["params"].clone());
                        }
                        let mut result = answer(&method, &req["params"]);
                        if result.get("callId").is_some() {
                            result["inputDeviceName"] = json!(socket);
                        }
                        let res = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                        if w.write_all(format!("{}\n", res).as_bytes()).is_err() {
                            break;
                        }
                        if method == "startCall" || method == "startGroupCall" {
                            let n = json!({"jsonrpc": "2.0", "method": "callEvent", "params": {
                                "subscription": 0, "result": {"callId": 9, "state": "CONNECTED",
                                "isOutgoing": true, "inputDeviceName": socket}}});
                            thread::sleep(Duration::from_millis(500));
                            w.write_all(format!("{}\n", n).as_bytes()).unwrap();
                        }
                        if method == "subscribeCallEvents" {
                            for mut ev in events.clone() {
                                ev["inputDeviceName"] = json!(socket);
                                let n = json!({"jsonrpc": "2.0", "method": "callEvent",
                                               "params": {"subscription": 0, "result": ev}});
                                w.write_all(format!("{}\n", n).as_bytes()).unwrap();
                                thread::sleep(Duration::from_millis(300));
                            }
                        }
                    }
                });
            }
        });
        let audio = UnixListener::bind(&audio_path).unwrap();
        let video = UnixListener::bind(&video_path).unwrap();
        let endpoint = rpc::Endpoint::Unix(rpc_path.to_string_lossy().into_owned());
        let _ = signal::connect(&endpoint, Duration::from_millis(200));
        start(Settings {
            endpoint,
            dm_allow: vec!["*".to_string()],
            model: std::env::var("CALL_TEST_MODEL")
                .unwrap_or_else(|_| "deepseek/deepseek-v4.1-flash-abliterated:floor".to_string()),
            call_model: String::new(),
            bot_name: "Crawly".to_string(),
            own_id: "+15550000000".to_string(),
            dm_prompt: "You are Crawly, a helpful assistant.".to_string(),
            store_path: dir.join("state.enc").to_string_lossy().into_owned(),
            cards_dir: dir.join("cards").to_string_lossy().into_owned(),
            state_key: "k".to_string(),
        });
        let (a, _) = audio.accept().unwrap();
        let (v, _) = video.accept().unwrap();
        (a, v, sent, dir)
    }

    /// What Crawly says, collected from the audio socket.
    struct Ears(Arc<Mutex<Vec<u8>>>);

    impl Ears {
        fn on(a: &UnixStream) -> Ears {
            let heard = Arc::new(Mutex::new(Vec::<u8>::new()));
            let (h, mut reader) = (heard.clone(), a.try_clone().unwrap());
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    h.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
            Ears(heard)
        }

        /// Crawly's next words, waiting up to `secs` for them to start and finish.
        fn next(&self, secs: u64) -> String {
            let deadline = Instant::now() + Duration::from_secs(secs);
            let (mut last_len, mut still) = (0, 0);
            while Instant::now() < deadline {
                thread::sleep(Duration::from_millis(500));
                let len = self.0.lock().unwrap().len();
                if len > 0 && len == last_len {
                    still += 1;
                    if still >= 4 {
                        break;
                    }
                } else {
                    still = 0;
                }
                last_len = len;
            }
            let pcm = std::mem::take(&mut *self.0.lock().unwrap());
            if pcm.is_empty() {
                return String::new();
            }
            let wav = audio::call_pcm_to_wav16k(&pcm);
            voice::transcribe(&wav)
                .or_else(|e| {
                    eprintln!(
                        "(transcribing {} s failed: {}; again)",
                        pcm.len() / SECOND,
                        e
                    );
                    voice::transcribe(&wav)
                })
                .unwrap()
        }

        fn clear(&self) {
            self.0.lock().unwrap().clear();
        }
    }

    /// Talk into the call (real time), then a moment of quiet.
    fn speak_into(a: &mut UnixStream, pcm: &[u8]) {
        for w in pcm.chunks(WINDOW) {
            a.write_all(w).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..80 {
            a.write_all(&[0u8; WINDOW]).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The tunnel says who's in the group call and who speaks.
    fn people(v: &mut UnixStream, people: &[&str], speaker: &str) {
        let json = json!({"people": people, "speaker": speaker, "camera": speaker}).to_string();
        let mut msg = vec![b'P'];
        msg.extend_from_slice(&(json.len() as u32).to_le_bytes());
        msg.extend_from_slice(json.as_bytes());
        v.write_all(&msg).unwrap();
    }

    const ALICE: &str = "11111111-1111-1111-1111-111111111111";
    const BOB: &str = "22222222-2222-2222-2222-222222222222";

    fn contacts(method: &str, _params: &Value) -> Value {
        match method {
            "acceptCall" => json!({"callId": 9}),
            "startCall" | "startGroupCall" => json!({"callId": 9}),
            "listContacts" => json!([
                {"uuid": ALICE, "number": "+15550001111", "profile": {"givenName": "Alice"}},
                {"uuid": BOB, "number": "+15550002222", "profile": {"givenName": "Bob"}}]),
            "send" => json!({"timestamp": 1}),
            _ => json!({}),
        }
    }

    /// A wake-up call someone asked for: Crawly calls and opens with it.
    #[test]
    #[ignore]
    fn planned_call_end_to_end() {
        plan(Planned {
            until: i64::MAX,
            revoked: Default::default(),
            assignment: None,
            due: 0,
            target: Target::Person {
                id: "+15550001111".to_string(),
                name: "Alice".to_string(),
            },
            purpose:
                "wake her up with a short, warm, beautiful motivational speech for the morning"
                    .to_string(),
            asked_by: "Alice".to_string(),
            report_to: "+15550001111".to_string(),
            tries: 0,
        });
        let (a, _v, _sent, dir) = harness("planned", Vec::new(), contacts);
        let ears = Ears::on(&a);
        let opening = ears.next(60);
        eprintln!("opening: {}", opening);
        let lower = opening.to_lowercase();
        assert!(
            ["morning", "wake", "rise", "day"]
                .iter()
                .any(|w| lower.contains(w)),
            "{}",
            opening
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group call: Alice and Bob talk to each other (Crawly keeps quiet), then Alice asks
    /// Crawly something and Bob adds to it while Crawly thinks: one answer covers both.
    #[test]
    #[ignore]
    fn group_call_end_to_end() {
        let ring = |state: &str| {
            json!({"callId": 9, "state": state, "uuid": ALICE, "isOutgoing": false,
                   "groupId": "R3JvdXBJZA=="})
        };
        let (mut a, mut v, _sent, dir) = harness(
            "group",
            vec![ring("RINGING_INCOMING"), ring("CONNECTED")],
            contacts,
        );
        let ears = Ears::on(&a);
        people(&mut v, &[ALICE, BOB], ALICE);
        let greeting = ears.next(40);
        eprintln!("greeting: {}", greeting);
        assert!(!greeting.is_empty(), "no greeting");

        // Chatter between them
        speak_into(
            &mut a,
            &said_by(
                "Bob, did you finish the slides for tomorrow's meeting?",
                "jessica",
            ),
        );
        people(&mut v, &[ALICE, BOB], BOB);
        speak_into(
            &mut a,
            &said_by(
                "Almost, I still need one more chart for the budget.",
                "liam",
            ),
        );
        let quiet = ears.next(10);
        eprintln!("during their chatter: {:?}", quiet);

        // Alice asks Crawly; Bob adds to it right away
        ears.clear();
        people(&mut v, &[ALICE, BOB], ALICE);
        let asked = Instant::now();
        speak_into(
            &mut a,
            &said_by("Crawly, what's the capital of Australia?", "jessica"),
        );
        people(&mut v, &[ALICE, BOB], BOB);
        speak_into(
            &mut a,
            &said_by("And roughly how many people live there?", "liam"),
        );
        let answer = ears.next(60);
        eprintln!("answer after {:?}: {}", asked.elapsed(), answer);
        let lower = answer.to_lowercase();
        assert!(lower.contains("canberra"), "{}", answer);
        assert!(
            quiet.trim().is_empty() || quiet.len() < 60,
            "talked during their chatter: {}",
            quiet
        );

        // Bob asks to be called back later
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn call_end_to_end() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("crawly-call-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rpc_path = dir.join("rpc.sock");
        let audio_path = dir.join("call.sock");
        let video_path = dir.join("call.sock.video");
        let (host, port) =
            crate::http::parse_url(&format!("http://{}", env("CALL_TEST_WEBUI"))).unwrap();
        agent::init(agent::Settings {
            webui_host: host,
            webui_port: port,
            webui_api_key: env("CALL_TEST_WEBUI_KEY"),
            image_api_url: std::env::var("CALL_TEST_IMAGE_API").unwrap_or_default(),
            image_api_key: std::env::var("CALL_TEST_IMAGE_KEY").unwrap_or_default(),
            image_model: "qwen-image-3-uncensored".to_string(),
            image_models: Vec::new(),
            mcp_config: "/nonexistent".to_string(),
            vision_model: std::env::var("CALL_TEST_VISION")
                .unwrap_or_else(|_| "moonshotai/kimi-k3.1-pro".to_string()),
            audio_model: String::new(),
            song_api_url: String::new(),
            song_api_key: String::new(),
            song_models: Vec::new(),
            session_key: "k".to_string(),
            admins: Vec::new(),
        });
        voice::init(voice::Settings {
            api_url: "https://openrouter.ai/api/v1".to_string(),
            api_key: env("OPENROUTER_API_KEY"),
            stt_model: "mistralai/voxtral-mini-transcribe-3-0".to_string(),
            tts_voice: "jessica".to_string(),
        });

        // Fake signal-cli: call events on the first connection, sends on the second
        let listener = UnixListener::bind(&rpc_path).unwrap();
        let socket = format!("unix:{}", audio_path.display());
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sent_in = sent.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let socket = socket.clone();
                let sent = sent_in.clone();
                thread::spawn(move || {
                    let mut w = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
                        let id = req["id"].clone();
                        let method = req["method"].as_str().unwrap_or("").to_string();
                        let result = match method.as_str() {
                            "acceptCall" => json!({"callId": 7, "inputDeviceName": socket}),
                            "send" => {
                                sent.lock().unwrap().push(req["params"].clone());
                                json!({"timestamp": 1})
                            }
                            _ => json!({}),
                        };
                        let res = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        w.write_all(format!("{}\n", res).as_bytes()).unwrap();
                        if method == "subscribeCallEvents" {
                            for state in ["RINGING_INCOMING", "CONNECTED"] {
                                let ev = json!({"jsonrpc": "2.0", "method": "callEvent", "params": {
                                    "subscription": 0, "result": {"callId": 7, "state": state,
                                    "number": "+15550001111", "isOutgoing": false,
                                    "inputDeviceName": socket}}});
                                w.write_all(format!("{}\n", ev).as_bytes()).unwrap();
                                thread::sleep(Duration::from_millis(300));
                            }
                        }
                    }
                });
            }
        });
        // Fake tunnel
        let audio = UnixListener::bind(&audio_path).unwrap();
        let video = UnixListener::bind(&video_path).unwrap();

        // A persona for the caller's chat, like one picked with `persona 1`
        let cards_dir = dir.join("cards").to_string_lossy().into_owned();
        if std::env::var("CALL_TEST_PERSONA").is_ok() {
            use base64::prelude::*;
            let json = r#"{"spec":"chara_card_v2","data":{"name":"Captain Barnacle","description":"{{char}} is a grumpy old pirate captain who talks like a pirate (arr, matey, ye) and calls everyone landlubber.","first_mes":"Arr."}}"#;
            let mut text = b"chara\0".to_vec();
            text.extend(BASE64_STANDARD.encode(json).bytes());
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            for (kind, data) in [(&b"tEXt"[..], text), (&b"IEND"[..], Vec::new())] {
                png.extend((data.len() as u32).to_be_bytes());
                png.extend(kind);
                png.extend(&data);
                png.extend([0u8; 4]);
            }
            let mut store = cards::CardStore::open_migrating(&cards_dir, "k", "k");
            store.add("+15550001111", &png).unwrap();
            store.set_persona("+15550001111", 1).unwrap();
        }
        let endpoint = rpc::Endpoint::Unix(rpc_path.to_string_lossy().into_owned());
        let _ = signal::connect(&endpoint, Duration::from_millis(200));
        start(Settings {
            endpoint,
            dm_allow: vec!["*".to_string()],
            model: std::env::var("CALL_TEST_MODEL")
                .unwrap_or_else(|_| "deepseek/deepseek-v4.1-flash-abliterated:floor".to_string()),
            call_model: String::new(),
            bot_name: "Crawly".to_string(),
            own_id: "+15550000000".to_string(),
            dm_prompt: "You are Crawly, a helpful assistant.".to_string(),
            store_path: dir.join("state.enc").to_string_lossy().into_owned(),
            cards_dir,
            state_key: "k".to_string(),
        });
        let (mut a, _) = audio.accept().unwrap();
        let (mut v, _) = video.accept().unwrap();
        let reader = a.try_clone().unwrap();
        let heard = Arc::new(Mutex::new(Vec::<u8>::new()));
        let heard_in = heard.clone();
        thread::spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                heard_in.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        // Our "camera": a red frame
        let mut frame = vec![b'F'];
        frame.extend_from_slice(&64u32.to_le_bytes());
        frame.extend_from_slice(&36u32.to_le_bytes());
        frame.extend((0..64 * 36).flat_map(|_| [220u8, 20, 20, 255]));
        v.write_all(&frame).unwrap();

        let speak_into = |a: &mut UnixStream, pcm: &[u8]| {
            for w in pcm.chunks(WINDOW) {
                a.write_all(w).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
            // The end of speech is heard after 0.7 s of this
            for _ in 0..70 {
                a.write_all(&[0u8; WINDOW]).unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        };
        let take_heard = |secs: u64| {
            let begun = Instant::now();
            let deadline = begun + Duration::from_secs(secs);
            let mut first: Option<Duration> = None;
            let mut last_len = 0;
            let mut still = 0;
            while Instant::now() < deadline {
                thread::sleep(Duration::from_millis(500));
                let len = heard.lock().unwrap().len();
                if len > 0 && first.is_none() {
                    first = Some(begun.elapsed());
                    eprintln!(
                        "first audio {:?} after they stopped talking",
                        first.unwrap()
                    );
                }
                if len > 0 && len == last_len {
                    still += 1;
                    if still >= 4 {
                        break;
                    }
                } else {
                    still = 0;
                }
                last_len = len;
            }
            let pcm = std::mem::take(&mut *heard.lock().unwrap());
            if pcm.is_empty() {
                return String::new();
            }
            voice::transcribe(&audio::call_pcm_to_wav16k(&pcm)).unwrap()
        };

        let greeting = take_heard(40);
        eprintln!("greeting: {}", greeting);
        assert!(!greeting.is_empty(), "no greeting");

        let started = Instant::now();
        speak_into(
            &mut a,
            &said("What is two plus two? And what colour is my camera showing?"),
        );
        let answer = take_heard(60);
        eprintln!("answer after {:?}: {}", started.elapsed(), answer);
        assert!(!answer.is_empty(), "no answer");

        if std::env::var("CALL_TEST_IMAGE_API").is_ok() {
            // Crawly's camera: what it shows comes back on the video socket
            let shown = Arc::new(AtomicBool::new(false));
            let shown_in = shown.clone();
            let mut vr = v.try_clone().unwrap();
            thread::spawn(move || {
                let mut kind = [0u8; 1];
                while vr.read_exact(&mut kind).is_ok() {
                    match kind[0] {
                        b'F' => {
                            let mut dims = [0u8; 8];
                            vr.read_exact(&mut dims).unwrap();
                            let mut px = vec![0u8; 960 * 960 * 4];
                            vr.read_exact(&mut px).unwrap();
                        }
                        b'E' => {
                            let mut on = [0u8; 1];
                            vr.read_exact(&mut on).unwrap();
                            if on[0] == 1 {
                                shown_in.store(true, Ordering::SeqCst);
                            }
                        }
                        _ => break,
                    }
                }
            });
            let started = Instant::now();
            speak_into(
                &mut a,
                &said("Make me a picture of a fluffy orange cat wearing sunglasses, and look up today's weather in Prague."),
            );
            eprintln!("right away: {}", take_heard(30));
            eprintln!("spoken within {:?}", started.elapsed());
            for _ in 0..3 {
                let more = take_heard(120);
                eprintln!("later ({:?}): {}", started.elapsed(), more);
                if shown.load(Ordering::SeqCst)
                    && sent
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|m| m["attachments"].is_array())
                {
                    break;
                }
            }
            assert!(
                shown.load(Ordering::SeqCst),
                "the image never went on camera"
            );
            let captions: Vec<String> = sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["attachments"].is_array())
                .map(|m| m["message"].as_str().unwrap_or("").to_string())
                .collect();
            eprintln!("sent with a caption: {:?}", captions);
            assert!(!captions.is_empty(), "the image never went to the chat");
        }
        speak_into(&mut a, &said("Okay, thanks, bye!"));
        let bye = take_heard(40);
        eprintln!("goodbye: {}", bye);
        let sent = sent.lock().unwrap();
        eprintln!("chat messages: {}", sent.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
