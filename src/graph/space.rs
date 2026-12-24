//! One spatial state for the live archive. A Graph owns its own evidence,
//! adjacency and retrieval. Only anonymous local topology leaves that Graph.
//! Other graphs can influence equilibrium, never the set or rank of evidence.
use super::{Archive, Topology};
use crate::{crypto, retention};
use std::{
    f32::consts::TAU,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
};

pub type Point = [f32; 3];

pub struct Layer {
    /// Opaque, keyed symmetry breaker. No participant or topic keys.
    pub token: u64,
    pub topology: Topology,
    pub dormant: usize,
}

pub struct Frame {
    pub stamp: Stamp,
    pub layers: Vec<Layer>,
    /// Concatenated in layer order. All coordinates use the same origin
    /// and unit, including for disconnected components and singletons.
    pub positions: Vec<Point>,
    pub structural: Vec<Point>,
}

// A withdrawal may reach the event loop before the archive changes. Fence
// the active frame, in-flight computation and downstream consumers together.
static EDITION: AtomicU64 = AtomicU64::new(0);

pub fn invalidate() {
    EDITION.fetch_add(1, Ordering::AcqRel);
}

#[derive(Clone, Copy)]
pub struct Stamp {
    pub edition: u64,
    until: i64,
}

impl Stamp {
    pub fn current(self) -> bool {
        self.edition == EDITION.load(Ordering::Acquire) && self.until > retention::now()
    }

    pub fn retire(self) {
        let _ = EDITION.compare_exchange(
            self.edition,
            self.edition.wrapping_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub fn publishable(self) -> bool {
        if !self.current() {
            return false;
        }
        if crate::channel::active().any_pending_withdrawal() {
            self.retire();
            return false;
        }
        self.current()
    }
}

#[derive(Default)]
struct State {
    pending: Option<(Stamp, Vec<Layer>)>,
    frame: Option<Arc<Frame>>,
}

/// One worker per live archive, independent of any renderer. Disposable
/// permission-scoped views never register here or read the shared state.
pub struct Space {
    wake: SyncSender<()>,
    state: Arc<Mutex<State>>,
    sent: Option<(u64, u64)>,
}

impl Space {
    pub fn start() -> Self {
        let (wake, rx) = mpsc::sync_channel(1);
        let state = Arc::new(Mutex::new(State::default()));
        let inbox = state.clone();
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                let Some((stamp, layers)) = inbox.lock().unwrap().pending.take() else {
                    continue;
                };
                let Some(frame) = solve(stamp, layers, || stamp.current()) else {
                    continue;
                };
                let mut state = inbox.lock().unwrap();
                if stamp.current() {
                    state.frame = Some(Arc::new(frame));
                }
            }
        });
        Self {
            wake,
            state,
            sent: None,
        }
    }

    pub fn current(&self) -> Option<Arc<Frame>> {
        let state = self.state.lock().unwrap();
        state.frame.as_ref().filter(|f| f.stamp.current()).cloned()
    }

    pub fn refresh(&mut self, archive: &Archive, key: &str) {
        self.refresh_unless(archive, key, || {
            crate::channel::active().any_pending_withdrawal()
        });
    }

    fn refresh_unless(&mut self, archive: &Archive, key: &str, pending: impl FnOnce() -> bool) {
        let revision = archive.revision();
        if self.sent == Some((revision, EDITION.load(Ordering::Acquire))) {
            return;
        }
        let stamp = Stamp {
            edition: EDITION.fetch_add(1, Ordering::AcqRel) + 1,
            until: archive
                .chats
                .values()
                .map(|g| g.deadline())
                .min()
                .unwrap_or(i64::MAX),
        };
        *self.state.lock().unwrap() = State::default();
        if pending() || !stamp.current() {
            return;
        }
        let layers = snapshot(archive, key);
        self.state.lock().unwrap().pending = Some((stamp, layers));
        let _ = self.wake.try_send(());
        self.sent = Some((revision, stamp.edition));
    }
}

pub(crate) fn snapshot(archive: &Archive, key: &str) -> Vec<Layer> {
    let now = retention::now();
    // Keep established layer identities. The same local record number in
    // two chats must never give the two particles an identical initial state.
    let salt = crypto::derive(key, b"memory portrait v1");
    let mut layers = Vec::new();
    for (chat, g) in &archive.chats {
        let (active, dormant) = g.shape(now);
        if active + dormant == 0 {
            continue;
        }
        let seed = crypto::derive(&salt, chat.as_bytes());
        let token = seed
            .bytes()
            .fold(0u64, |h, x| h.wrapping_mul(31).wrapping_add(x as u64));
        let mut topology = g.topology(now);
        for id in &mut topology.seeds {
            let mut h = DefaultHasher::new();
            (token, *id).hash(&mut h);
            *id = h.finish();
        }
        layers.push(Layer {
            token,
            topology,
            dormant,
        });
    }
    layers.sort_unstable_by_key(|l| l.token);
    layers
}

fn solve(stamp: Stamp, layers: Vec<Layer>, current: impl Fn() -> bool) -> Option<Frame> {
    let positions = settle(&layers, true, &current)?;
    let structural = if layers
        .iter()
        .any(|l| l.topology.cohesion > 0. || l.topology.edges.iter().any(|e| e.semantic > 0.))
    {
        settle(&layers, false, current)?
    } else {
        positions.clone()
    };
    Some(Frame {
        stamp,
        layers,
        positions,
        structural,
    })
}

// Public factors: local topic links, non-topic relationships, participant
// load and overall semantic cohesion. No topic, user or spatial axis.
const CHANNELS: usize = 4;
type Factors = [f32; CHANNELS];

struct Field {
    factors: Vec<Factors>,
    layers: Vec<Contribution>,
    totals: Factors,
}

struct Contribution {
    range: std::ops::Range<usize>,
    mass: Factors,
    moment: [Point; CHANNELS],
}

impl Field {
    fn new(layers: &[Layer], topics: bool) -> Self {
        let mut factors = Vec::new();
        let mut contributions = Vec::new();
        let mut totals = [0.; CHANNELS];
        for layer in layers {
            let t = &layer.topology;
            let start = factors.len();
            let end = start + t.seeds.len();
            if start == end {
                continue;
            }
            let cohesion = if topics { t.cohesion } else { 0. };
            factors.resize(end, [0., 0., 0., cohesion]);
            for e in &t.edges {
                for i in [e.a, e.b] {
                    let f = &mut factors[start + i];
                    if topics {
                        f[0] += e.semantic as f32;
                    }
                    f[1] += (e.weight - e.semantic) as f32;
                }
            }
            for (members, w) in &t.affinities {
                for &i in members {
                    factors[start + i][2] += w;
                }
            }
            let mut mass = [0.; CHANNELS];
            for f in &mut factors[start..end] {
                for (value, local) in f.iter_mut().zip(&mut mass) {
                    // Bound a hub's contribution without binning its evidence.
                    *value /= 1. + *value;
                    *local += *value;
                }
            }
            for (sum, v) in totals.iter_mut().zip(mass) {
                *sum += v;
            }
            contributions.push(Contribution {
                range: start..end,
                mass,
                moment: [[0.; 3]; CHANNELS],
            });
        }
        Self {
            factors,
            layers: contributions,
            totals,
        }
    }

    /// Aggregate the first spatial moment per channel, then subtract the
    /// current layer. No message-to-message match, global neighbour list or
    /// traversable link. Equal opposing forces; O(nodes + layers) per pass.
    fn apply(&mut self, p: &[Point], force: &mut [Point]) {
        if self.layers.len() < 2 {
            return;
        }
        let mut world = [[0.; 3]; CHANNELS];
        for layer in &mut self.layers {
            layer.moment = [[0.; 3]; CHANNELS];
            for i in layer.range.clone() {
                for (m, f) in layer.moment.iter_mut().zip(self.factors[i]) {
                    for (v, x) in m.iter_mut().zip(p[i]) {
                        *v += f * x;
                    }
                }
            }
            for (sum, local) in world.iter_mut().zip(layer.moment) {
                for k in 0..3 {
                    sum[k] += local[k];
                }
            }
        }
        for layer in &self.layers {
            for i in layer.range.clone() {
                for (c, sum) in world.iter().enumerate() {
                    let outside = self.totals[c] - layer.mass[c];
                    if outside == 0. {
                        continue;
                    }
                    let gain = self.factors[i][c] / self.totals[c].max(1.);
                    for (k, x) in sum.iter().enumerate() {
                        force[i][k] += gain * (x - layer.moment[c][k] - outside * p[i][k]);
                    }
                }
            }
        }
    }
}

pub fn distance(a: Point, b: Point) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// One equilibrium, including repulsion, inertia, and a single translation
/// constraint at (0,0,0). Neither a layer nor a message has a positional target.
fn settle(layers: &[Layer], topics: bool, current: impl Fn() -> bool) -> Option<Vec<Point>> {
    let seeds: Vec<_> = layers
        .iter()
        .flat_map(|l| l.topology.seeds.iter().copied())
        .collect();
    let n = seeds.len();
    if n < 2 {
        return Some(vec![[0.; 3]; n]);
    }
    let mut p: Vec<Point> = seeds
        .iter()
        .map(|seed| {
            let z = (*seed as u32 as f32 / u32::MAX as f32) * 2. - 1.;
            let (s, c) = ((*seed >> 32) as f32 / u32::MAX as f32 * TAU).sin_cos();
            let r = (1. - z * z).max(0.).sqrt();
            [r * c, r * s, z]
        })
        .collect();
    let mut field = Field::new(layers, topics);
    let mut load = vec![0f32; n];
    let mut springs = Vec::new();
    let mut sets = Vec::new();
    let mut base = 0;
    for layer in layers {
        let t = &layer.topology;
        for e in &t.edges {
            let w = if topics {
                e.weight
            } else {
                e.weight - e.semantic
            } as f32;
            if w > 0. {
                let (i, j) = (base + e.a, base + e.b);
                load[i] += w;
                load[j] += w;
                springs.push((i, j, w));
            }
        }
        for (members, w) in &t.affinities {
            for &i in members {
                load[base + i] += w;
            }
            sets.push((base, members, *w));
        }
        base += t.seeds.len();
    }
    let mut force = vec![[0.; 3]; n];
    let mut order: Vec<_> = (0..n).collect();
    order.sort_unstable_by_key(|&i| seeds[i]);
    // Each unordered pair contributes to both endpoints. Offset d and n-d
    // are the same pairs. The even antipode needs just half a sweep.
    let span = n / 2;
    let samples = span.min(64);
    let scale = span as f32 / (samples as f32 * (n - 1) as f32);
    let mut offsets = vec![0; samples];
    let confinement = 1. / (n as f32).sqrt();
    for pass in 0..120 {
        if !current() {
            return None;
        }
        force.fill([0.; 3]);
        field.apply(&p, &mut force);
        for &(i, j, w) in &springs {
            for k in 0..3 {
                let f = w * (p[j][k] - p[i][k]);
                force[i][k] += f;
                force[j][k] -= f;
            }
        }
        for &(base, members, w) in &sets {
            let mut center = [0.; 3];
            for &i in members {
                for (v, x) in center.iter_mut().zip(p[base + i]) {
                    *v += x;
                }
            }
            let count = members.len() as f32;
            for &i in members {
                let i = base + i;
                for (k, sum) in center.iter().enumerate() {
                    force[i][k] += w * (sum - count * p[i][k]) / (count - 1.);
                }
            }
        }
        // Every node participates. Rotate through bounded repulsion samples
        // in seed order on large archives, always updating both endpoints.
        for (k, offset) in offsets.iter_mut().enumerate() {
            *offset = 1 + (k * span / samples + pass) % span;
        }
        for (index, &i) in order.iter().enumerate() {
            for &offset in &offsets {
                if 2 * offset == n && index >= span {
                    continue;
                }
                let slot = index + offset;
                let j = order[if slot < n { slot } else { slot - n }];
                let d = distance(p[i], p[j]).max(0.001);
                let gain = scale / (d * d * d);
                for axis in 0..3 {
                    let f = (p[i][axis] - p[j][axis]) * gain;
                    force[i][axis] += f;
                    force[j][axis] -= f;
                }
            }
        }
        let mut center = [0.; 3];
        let mut movement = 0f32;
        for &i in &order {
            let f: Point = std::array::from_fn(|k| force[i][k] - confinement * p[i][k]);
            let length = distance(f, [0.; 3]);
            let step =
                (0.45 / (1. + load[i])).min((1. - pass as f32 / 120.) * 0.16 / length.max(1e-8));
            movement = movement.max(step * length);
            for k in 0..3 {
                p[i][k] += step * f[k];
                center[k] += p[i][k];
            }
        }
        for v in &mut p {
            for k in 0..3 {
                v[k] -= center[k] / n as f32;
            }
        }
        if movement < 0.0001 {
            break;
        }
    }
    Some(p)
}

#[cfg(test)]
pub(crate) fn fixture(layers: Vec<Layer>) -> Frame {
    solve(
        Stamp {
            edition: 0,
            until: i64::MAX,
        },
        layers,
        || true,
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        channel::{Message, Quote},
        graph::LocalEdge,
        retention::Change,
    };
    use std::time::{Duration, Instant};

    static LIVE_SPACE: Mutex<()> = Mutex::new(());

    fn sample(weight: f64, semantic: f64) -> Layer {
        Layer {
            token: 0,
            dormant: 0,
            topology: Topology {
                seeds: vec![0x1de5353433421, 0x923145679afc0dd1, 0x4987612401234567],
                affinities: vec![],
                cohesion: 0.,
                edges: vec![LocalEdge {
                    a: 0,
                    b: 2,
                    weight,
                    semantic,
                }],
            },
        }
    }

    #[test]
    fn stronger_local_links_reduce_separation_in_either_direction() {
        let run = |t: &Layer, topics| settle(std::slice::from_ref(t), topics, || true).unwrap();
        let gap = |t: &Layer, topics| {
            let p = run(t, topics);
            distance(p[0], p[2])
        };
        let topic = sample(1., 1.);
        let quote = sample(3., 0.);
        let unrelated = gap(&topic, false);
        assert!(gap(&topic, true) < unrelated);
        assert!(gap(&quote, true) < gap(&topic, true));
        assert_eq!(run(&quote, true), run(&quote, false));
        let mut participant = sample(0., 0.);
        participant.topology.affinities.push((vec![0, 2], 0.5));
        assert!(gap(&participant, false) < unrelated);
        let mut reversed = sample(3., 0.);
        reversed.topology.edges[0].a = 2;
        reversed.topology.edges[0].b = 0;
        assert_eq!(run(&quote, false), run(&reversed, false));
    }

    #[test]
    fn graph_positions_are_independent_of_storage_order() {
        let run = |swap| {
            let mut layer = sample(3., 0.);
            let t = &mut layer.topology;
            t.edges.push(LocalEdge {
                a: 1,
                b: 2,
                weight: 1.,
                semantic: 1.,
            });
            if swap {
                t.seeds.swap(0, 1);
                t.edges[0].a = 1;
                t.edges[1].a = 0;
            }
            let mut p = fixture(vec![layer]).positions;
            if swap {
                p.swap(0, 1);
            }
            p
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn matched_factors_align_both_ways_without_any_local_force_or_camera() {
        let force = |semantic, topics| {
            let layers = [sample(1., 1.), sample(1., semantic)];
            let mut field = Field::new(&layers, topics);
            let mut forces = [[0.; 3]; 6];
            let p = [
                [-1., 0., 0.],
                [0., 0., 0.],
                [-1., 0., 0.],
                [1., 0., 0.],
                [0., 0., 0.],
                [1., 0., 0.],
            ];
            field.apply(&p, &mut forces);
            forces
        };
        let aligned = force(1., true);
        assert!(aligned[0][0] > 0. && aligned[3][0] < 0.);
        assert_eq!(aligned[0][0], -aligned[3][0]);
        assert_eq!(aligned[1], [0.; 3]);
        assert_eq!(force(0., true), [[0.; 3]; 6]);
        assert_eq!(force(1., false), [[0.; 3]; 6]);
    }

    fn say(chat: &str, timestamp: i64, text: &str) -> Message {
        Message {
            group_id: Some(chat.into()),
            sender: format!("sender{timestamp}"),
            text: text.into(),
            timestamp,
            ..Default::default()
        }
    }

    #[test]
    fn changing_only_content_moves_another_graph_but_cannot_change_its_recall() {
        let mut a = Archive::default();
        for (chat, words) in [
            ("west", ["cedar lantern", "cedar lantern", "canoe"]),
            ("east", ["copper kettle", "marble bench", "indigo"]),
        ] {
            for (i, text) in words.iter().enumerate() {
                a.insert(chat, say(chat, i as i64 + 1, text));
            }
        }
        let read = |a: &Archive| {
            let g = &a.chats["west"];
            (
                g.lookup(Some("copper"), 0),
                g.nearest(&[1].into()),
                g.outline(None, 0),
            )
        };
        let base = read(&a);
        assert!(base.0.is_none() && !base.1.is_empty());
        let before = fixture(snapshot(&a, "test"));
        let west = before
            .layers
            .iter()
            .position(|l| !l.topology.edges.is_empty())
            .unwrap();
        let target = Quote {
            id: 2,
            author: "sender2".into(),
            text: String::new(),
        };
        a.change("east", Change::Edit(target.clone(), "copper kettle".into()));
        let after = fixture(snapshot(&a, "test"));
        assert_eq!(before.structural, after.structural);
        assert_eq!(after.positions.len(), 6);
        let i = west * 3;
        let gap = |f: &Frame| distance(f.positions[i], f.positions[i + 1]);
        assert!((gap(&after) - gap(&before)).abs() > 1e-4);
        for k in 0..3 {
            assert!(after.positions.iter().map(|p| p[k]).sum::<f32>().abs() < 1e-5);
        }
        assert!(after
            .layers
            .iter()
            .all(|l| l.topology.edges.len() == 1
                && l.topology.edges.iter().all(|e| e.a < 3 && e.b < 3)));
        assert_eq!(base, read(&a));
        a.change("east", Change::Edit(target, "marble bench".into()));
        assert_eq!(before.positions, fixture(snapshot(&a, "test")).positions);
        a.forget("east");
        let forgotten = fixture(snapshot(&a, "test"));
        assert_eq!(forgotten.positions.len(), 3);
        let mut west_only = snapshot(&a, "test");
        west_only.retain(|l| l.dormant == 0);
        assert_eq!(forgotten.positions, fixture(west_only).positions);
    }

    #[test]
    #[ignore = "requires pinned local MEMORY_MODEL_DIR"]
    fn multilingual_weak_similarity_moves_another_layer_without_creating_edges() {
        crate::semantic::start();
        let mut a = Archive::default();
        for (chat, texts) in [
            (
                "west",
                ["I need to buy a car.", "Na silnici stojí nákladní vůz."],
            ),
            (
                "east",
                [
                    "Můj pes se ztratil v lese.",
                    "A kitten is hiding under a bed.",
                ],
            ),
        ] {
            for (i, s) in texts.into_iter().enumerate() {
                let mut m = say(chat, i as i64 + 1, s);
                m.profile_labels(&Default::default());
                a.insert(chat, m);
            }
        }
        let solve = |a: &mut Archive| {
            let revision = a.revision();
            while a.chats.values().any(|g| g.knowledge.semantic.busy()) {
                a.reflect();
            }
            assert!(a.revision() > revision);
            let layers = snapshot(a, "test");
            assert!(layers.iter().all(|l| l.topology.edges.is_empty()));
            fixture(layers)
        };
        let before = solve(&mut a);
        let west = a.chats["west"].topology(retention::now()).cohesion;
        assert!(west > 0.);
        let i = before
            .layers
            .iter()
            .position(|l| l.topology.cohesion == west)
            .unwrap();
        // A uniform layer factor changes the attraction *between* layers.
        // With two particles per layer, their internal separations can both
        // stay at equilibrium while the separation of the two layers changes.
        let gap = |f: &Frame| {
            let center = |i: usize| {
                std::array::from_fn(|k| (f.positions[i][k] + f.positions[i + 1][k]) / 2.)
            };
            distance(center(0), center(2))
        };
        let q = Quote {
            id: 2,
            author: "sender2".into(),
            text: String::new(),
        };
        a.change(
            "east",
            Change::Edit(q.clone(), "The airport is closed for repairs.".into()),
        );
        let changed = solve(&mut a);
        assert_eq!(before.structural, changed.structural);
        assert_eq!(changed.layers[i].topology.cohesion, west);
        assert_ne!(
            before.layers[1 - i].topology.cohesion,
            changed.layers[1 - i].topology.cohesion
        );
        let shift =
            before.layers[1 - i].topology.cohesion - changed.layers[1 - i].topology.cohesion;
        assert!((gap(&changed) - gap(&before)) * shift.signum() > 1e-5);
        assert_ne!(before.positions[2 * i], changed.positions[2 * i]);
        a.change("east", Change::Delete(q));
        let removed = fixture(snapshot(&a, "test"));
        assert_eq!(removed.layers[1 - i].topology.cohesion, 0.);
        assert_eq!(removed.structural, removed.positions);
    }

    #[test]
    fn live_worker_rebuilds_after_expiry_and_withdrawal_without_a_publisher() {
        let _guard = LIVE_SPACE.lock().unwrap();
        let mut space = Space::start();
        let mut archive = Archive::default();
        let frame = |space: &Space| {
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(frame) = space.current() {
                    return frame;
                }
                assert!(Instant::now() < end, "worker did not publish");
                std::thread::yield_now();
            }
        };
        archive.insert("one", say("one", 1, "permanent"));
        space.refresh(&archive, "test");
        let first = frame(&space);
        assert_eq!(first.positions, [[0.; 3]]);
        let now = retention::now();
        archive.insert(
            "two",
            Message {
                ttl: Some(60),
                ..say("two", now, "temporary")
            },
        );
        space.refresh(&archive, "test");
        let both = frame(&space);
        assert!(!first.stamp.current());
        assert_eq!(both.positions.len(), 2);
        assert_eq!(both.positions[0], both.positions[1].map(|v| -v));
        assert!(distance(both.positions[0], both.positions[1]) > 0.);
        assert_eq!(both.stamp.until, now + 60_000);
        archive.expire(both.stamp.until);
        space.refresh(&archive, "test");
        assert!(!both.stamp.current());
        assert_eq!(frame(&space).positions, first.positions);
        invalidate();
        assert!(space.current().is_none());
        archive.change(
            "one",
            Change::Delete(Quote {
                id: 1,
                author: "sender1".into(),
                text: String::new(),
            }),
        );
        space.refresh(&archive, "test");
        assert!(frame(&space).layers.is_empty());
    }

    #[test]
    #[ignore = "optimized synthetic full-archive timing"]
    fn full_archive_scale() {
        let mut layers = vec![];
        for i in 0..12u64 {
            let n = if i == 0 { 1735 } else { 32 };
            let seeds = (0..n)
                .map(|k| {
                    let mut h = DefaultHasher::new();
                    (i, k).hash(&mut h);
                    h.finish()
                })
                .collect();
            let edges = (0..if i == 0 {
                6567
            } else {
                106 + usize::from(i <= 5)
            })
                .map(|k| {
                    let a = k % n;
                    let b = (a + 1 + k / n) % n;
                    let semantic = if k % 4 == 0 { 0. } else { 0.72 };
                    LocalEdge {
                        a,
                        b,
                        weight: if semantic == 0. { 3. } else { semantic },
                        semantic,
                    }
                })
                .collect();
            let affinities = (0..8).map(|j| ((j..n).step_by(8).collect(), 0.6)).collect();
            layers.push(Layer {
                token: i,
                dormant: 0,
                topology: Topology {
                    seeds,
                    edges,
                    affinities,
                    cohesion: 0.18,
                },
            });
        }
        let t = Instant::now();
        let result = fixture(layers);
        println!(
            "Two solves, 12 chats, 2087 nodes, 7738 links: {:?}",
            t.elapsed()
        );
        assert_eq!(
            result
                .layers
                .iter()
                .map(|l| l.topology.edges.len())
                .sum::<usize>(),
            7738
        );
        for positions in [&result.positions, &result.structural] {
            assert_eq!(positions.len(), 2087);
            for k in 0..3 {
                let mean =
                    positions.iter().map(|p| p[k] as f64).sum::<f64>() / positions.len() as f64;
                assert!(mean.abs() < 1e-6);
            }
        }
        assert!(settle(&result.layers, true, || false).is_none());
    }

    #[test]
    fn obsolete_alignment_and_retry_lose_publication_rights() {
        let _guard = LIVE_SPACE.lock().unwrap();
        let mut archive = Archive::default();
        let (wake, _rx) = mpsc::sync_channel(1);
        let mut space = Space {
            wake,
            state: Arc::default(),
            sent: None,
        };
        let take = |s: &Space| s.state.lock().unwrap().pending.take().unwrap().0;
        space.refresh(&archive, "synthetic");
        let first = take(&space);
        archive.insert(
            "room",
            Message {
                ttl: Some(60),
                ..say("room", retention::now(), "temporary")
            },
        );
        space.refresh(&archive, "synthetic");
        let second = take(&space);
        assert!(!first.current());
        assert!(second.current() && second.until < i64::MAX);
        assert!(!Stamp {
            until: retention::now(),
            ..second
        }
        .current());
        invalidate();
        assert!(!second.current());
        space.refresh_unless(&archive, "synthetic", || true);
        assert!(space.state.lock().unwrap().pending.is_none());
        space.refresh_unless(&archive, "synthetic", || false);
        let third = take(&space);
        second.retire();
        assert!(third.current());
        third.retire();
        space.refresh_unless(&archive, "synthetic", || false);
        assert!(take(&space).current());
    }
}
