//! Text-free view of the live graph. The worker receives only coloured, densely
//! renumbered meshes, never a Graph, a message, the state key or a chat ID.
use crate::{
    audio, crypto,
    graph::{Archive, PortraitEdge, Topology},
    retention, rpc,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use std::{
    f32::consts::TAU,
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::Duration,
};

pub fn directory() -> Option<PathBuf> {
    std::env::var("MEMORY_MAP_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

type Edge = (usize, usize, f32);
type Point = [f32; 3];
struct Mesh {
    hue: f32,
    active: usize,
    faded: usize,
    topology: Topology,
}
#[derive(Serialize)]
struct Cloud {
    hue: f32,
    total: usize,
    center: Point,
    structural: Vec<Point>,
    nodes: Vec<[f32; 4]>,
    edges: Vec<Edge>,
}

pub struct Publisher {
    tx: SyncSender<()>,
    latest: Arc<Mutex<Option<Vec<Mesh>>>>,
    sent: Option<u64>,
}
impl Publisher {
    pub fn start(endpoint: rpc::Endpoint) -> Option<Self> {
        let dir = directory()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(None));
        let inbox = latest.clone();
        std::thread::spawn(move || {
            let mut retry = None;
            let mut backoff = 5;
            loop {
                let update = if retry.is_some() {
                    rx.recv_timeout(Duration::from_secs(backoff))
                } else {
                    rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                match update {
                    Ok(()) => {
                        let Some(meshes) = inbox.lock().unwrap().take() else {
                            continue;
                        };
                        let clouds = layout(meshes);
                        let html = include_str!("portrait.html")
                            .replace("__CLOUDS__", &serde_json::to_string(&clouds).unwrap());
                        save(&dir, "memory.html", html.as_bytes());
                        retry = jpeg(&clouds);
                        if let Some(image) = &retry {
                            save(&dir, "avatar.jpg", image);
                        } else {
                            eprintln!("Memory portrait encoder failed");
                            continue;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return,
                }
                // Separate, unsubscribed connection: an avatar upload must not
                // take the chat RPC lock or delay typing and incoming calls.
                let data = format!(
                    "data:image/jpeg;filename=graph.jpg;base64,{}",
                    STANDARD.encode(retry.as_ref().unwrap())
                );
                let result =
                    rpc::Rpc::connect(&endpoint, Duration::from_secs(2)).and_then(|mut rpc| {
                        rpc.call("updateProfile", serde_json::json!({"avatar":data}))
                    });
                if result.is_ok() {
                    println!("Memory portrait updated");
                    retry = None;
                    backoff = 5;
                } else {
                    eprintln!("Memory portrait update failed; retrying");
                    backoff = (backoff * 2).min(300);
                }
            }
        });
        Some(Self {
            tx,
            latest,
            sent: None,
        })
    }
    pub fn refresh(&mut self, archive: &Archive, key: &str) {
        if self.sent == Some(archive.revision) {
            return;
        }
        let meshes = snapshot(archive, key);
        let mut latest = self.latest.lock().unwrap();
        *latest = Some(meshes);
        // One wake-up is enough. Never queue obsolete graphs behind an upload.
        let _ = self.tx.try_send(());
        self.sent = Some(archive.revision);
    }
}

fn save(dir: &Path, name: &str, bytes: &[u8]) {
    let tmp = dir.join(format!(".{name}.tmp"));
    let result = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes))
        .and_then(|_| fs::rename(tmp, dir.join(name)));
    if result.is_err() {
        eprintln!("Cannot write private memory portrait");
    }
}

fn snapshot(archive: &Archive, key: &str) -> Vec<Mesh> {
    let now = retention::now();
    let salt = crypto::derive(key, b"memory portrait v1");
    let mut meshes = Vec::new();
    for (chat, g) in &archive.chats {
        let (active, dormant) = g.shape(now);
        if active + dormant == 0 {
            continue;
        }
        let seed = crypto::derive(&salt, chat.as_bytes());
        let hue = seed
            .bytes()
            .fold(0u32, |h, x| h.wrapping_mul(31).wrapping_add(x as u32)) as f64
            / (u32::MAX as f64 + 1.);
        meshes.push(Mesh {
            hue: hue as f32,
            active,
            faded: dormant,
            topology: g.topology(now),
        });
    }
    meshes.sort_by(|a, b| a.hue.total_cmp(&b.hue));
    meshes
}

// These are free particles, not independent measurements on three axes.
// Both solves start from the same deterministic, isotropic scatter. All forces
// use differences between positions, never the seed as a target or a tether.
fn settle(topology: &Topology, topics: bool) -> Vec<Point> {
    let mut p: Vec<Point> = topology
        .seeds
        .iter()
        .map(|seed| {
            let z = (*seed as u32 as f32 / u32::MAX as f32) * 2. - 1.;
            let (s, c) = ((*seed >> 32) as f32 / u32::MAX as f32 * TAU).sin_cos();
            let r = (1. - z * z).max(0.).sqrt();
            [r * c, r * s, z]
        })
        .collect();
    let n = p.len();
    if n < 2 {
        return vec![[0.; 3]; n];
    }
    let mut load = vec![0f32; n];
    let springs: Vec<_> = topology
        .edges
        .iter()
        .filter_map(|e| {
            let w = if topics {
                e.weight
            } else {
                e.weight - e.semantic
            } as f32;
            if w <= 0. {
                return None;
            }
            load[e.a] += w;
            load[e.b] += w;
            Some((e.a, e.b, w))
        })
        .collect();
    for (members, w) in &topology.affinities {
        for &i in members {
            load[i] += w;
        }
    }
    let mut force = vec![[0.; 3]; n];
    // Sample in seed order so storage neighbours have no special relationship.
    let mut order: Vec<_> = (0..n).collect();
    order.sort_unstable_by_key(|&i| topology.seeds[i]);
    let samples = (n - 1).min(128);
    // Repulsion keeps unrelated points apart. Weak common confinement bounds
    // disconnected components; neither force is a memory or a retrieved link.
    let confinement = 1. / (n as f32).sqrt();
    for pass in 0..120 {
        force.fill([0.; 3]);
        // Momentum-balanced link forces. Replies remain directed in Signal,
        // but the quoted parent and its child attract each other equally.
        for &(i, j, w) in &springs {
            for k in 0..3 {
                let f = w * (p[j][k] - p[i][k]);
                force[i][k] += f;
                force[j][k] -= f;
            }
        }
        // One centroid per participant or exchange gives each member the
        // average attraction to the others without a quadratic participant clique.
        for (members, w) in &topology.affinities {
            let mut center = [0.; 3];
            for &i in members {
                for (v, x) in center.iter_mut().zip(p[i]) {
                    *v += x;
                }
            }
            let count = members.len() as f32;
            for &i in members {
                for (k, sum) in center.iter().enumerate() {
                    force[i][k] += w * (sum - count * p[i][k]) / (count - 1.);
                }
            }
        }
        // Exact for small chats. For larger clouds rotate through a bounded
        // sample; update both ends even for sampled interactions.
        for (index, &i) in order.iter().enumerate() {
            for k in 0..samples {
                let offset = 1 + (k * (n - 1) / samples + pass * 17) % (n - 1);
                let j = order[(index + offset) % n];
                let d = distance(p[i], p[j]).max(0.001);
                let gain = 0.5 / (samples as f32 * d * d * d);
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
            // High weighted degree increases inertia. Cap the *vector* step,
            // not individual coordinates, so the solver has no preferred axis.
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
    p
}

fn project_mesh(mesh: Mesh) -> Cloud {
    let n = mesh.active;
    let mut mass = vec![0f32; n];
    for &PortraitEdge { a, b, weight, .. } in &mesh.topology.edges {
        mass[a] += weight as f32;
        mass[b] += weight as f32;
    }
    let mut structural = settle(&mesh.topology, false);
    let mut positions = if mesh.topology.edges.iter().any(|e| e.semantic > 0.) {
        settle(&mesh.topology, true)
    } else {
        structural.clone()
    };
    let extent = positions
        .iter()
        .chain(&structural)
        .map(|p| distance(*p, [0.; 3]))
        .fold(0.01f32, f32::max);
    for p in positions.iter_mut().chain(&mut structural) {
        *p = p.map(|x| x / extent);
    }
    // Dormant counts sit outside the simulation. No hidden node can influence
    // either solve, or disclose its old links through its position.
    for i in 0..mesh.faded {
        let a = 2.399_963 * i as f32 + TAU * mesh.hue;
        let r = ((i as f32 + 0.5) / mesh.faded as f32).sqrt();
        let p = [r * a.cos(), r * a.sin(), -0.5];
        positions.push(p);
        structural.push(p);
    }
    let nodes = positions
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let [x, y, z] = p;
            let radius = if i < n {
                1. + mass[i].ln_1p() * 0.43
            } else {
                -1.
            };
            [x, y, z, radius]
        })
        .collect();
    Cloud {
        hue: mesh.hue,
        total: n + mesh.faded,
        center: [0.; 3],
        structural,
        nodes,
        edges: mesh
            .topology
            .edges
            .into_iter()
            .map(|e| (e.a, e.b, e.weight as f32))
            .collect(),
    }
}

fn distance(a: Point, b: Point) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

// Pack chat spheres without inventing edges between conversations.
fn layout(meshes: Vec<Mesh>) -> Vec<Cloud> {
    let total: usize = meshes.iter().map(|m| m.active + m.faded).sum();
    let mut layers: Vec<_> = meshes.into_iter().map(project_mesh).collect();
    layers.sort_by_key(|m| std::cmp::Reverse(m.total));
    let mut clouds: Vec<Cloud> = Vec::new();
    let mut lo = [0f32; 2];
    let mut hi = [0f32; 2];
    for mut mesh in layers {
        let r = (mesh.total as f32).powf(0.35);
        let mut center = [0., 0., r];
        if !clouds.is_empty() {
            let mut best = f32::MAX;
            for k in 0..48 {
                let (s, c) = (TAU * k as f32 / 48. + mesh.hue * TAU).sin_cos();
                let mut t = 0f32;
                for cloud in &clouds {
                    let [x, y, size] = cloud.center;
                    let delta = (size + r + 0.12).powi(2) - (x * s - y * c).powi(2);
                    if delta > 0. {
                        t = t.max(x * c + y * s + delta.sqrt());
                    }
                }
                if t < best {
                    best = t;
                    center = [c * t, s * t, r];
                }
            }
        }
        for k in 0..2 {
            lo[k] = lo[k].min(center[k] - r);
            hi[k] = hi[k].max(center[k] + r);
        }
        mesh.center = center;
        clouds.push(mesh);
    }
    let mut extent = 0.01f32;
    for cloud in &mut clouds {
        for k in 0..2 {
            cloud.center[k] -= (lo[k] + hi[k]) * 0.5;
        }
        let [x, y, r] = cloud.center;
        extent = extent.max(x.hypot(y) + r);
    }
    let dominant = clouds.first().map_or(0., |c| c.total as f32 / total as f32);
    let tuck = if clouds.len() > 1 {
        ((dominant - 0.65) * 4.).clamp(0., 1.)
    } else {
        0.
    };
    for cloud in &mut clouds {
        cloud.center = cloud.center.map(|v| v / extent);
        // Bring small satellites nearer the main cloud in a dominant-chat view.
        if tuck > 0. {
            let [x, y, r] = cloud.center;
            cloud.center = mix(
                cloud.center,
                [x * 0.73, y * 0.73, r * (r * 2.7).clamp(0.7, 1.22)],
                tuck,
            );
        }
    }
    clouds
}

fn mix(a: Point, b: Point, t: f32) -> Point {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn color(h: f32) -> Point {
    [0., 4., 2.].map(|shift| {
        let v = ((h * 6. + shift).rem_euclid(6.) - 3.).abs() - 1.;
        0.035 + v.clamp(0., 1.).powi(2)
    })
}
const SIZE: usize = 768;
struct Canvas(Vec<Point>);
impl Canvas {
    fn glow(&mut self, x: f32, y: f32, r: f32, c: Point, energy: f32, opacity: f32) {
        let area = |v: f32| ((v - r).max(0.) as usize)..(((v + r) as usize + 1).min(SIZE));
        for j in area(y) {
            for i in area(x) {
                let d = ((i as f32 - x).powi(2) + (j as f32 - y).powi(2)) / (r * r);
                if d >= 1. {
                    continue;
                }
                let pix = &mut self.0[j * SIZE + i];
                let falloff = (1. - d).powi(3);
                let a = energy * falloff;
                for k in 0..3 {
                    pix[k] = pix[k] * (1. - opacity * falloff) + a * c[k];
                }
            }
        }
    }
}
// Split connections in depth before compositing them with luminous cores.
// Halos add light; only the narrow core attenuates what is behind it.
fn render(clouds: &[Cloud]) -> Vec<u8> {
    let mut canvas = Canvas(vec![[0.001, 0.002, 0.009]; SIZE * SIZE]);
    let mid = SIZE as f32 / 2.;
    canvas.glow(mid, mid, mid, [0.06, 0.18, 0.6], 0.07, 0.);
    let mut layers = Vec::new();
    let mut queue = Vec::new();
    for (layer, cloud) in clouds.iter().enumerate() {
        let [cx, cy, r] = cloud.center.map(|v| v * mid * 0.9);
        let scale = (r / (cloud.nodes.len() as f32).sqrt() * 0.13).clamp(1.7, 17.);
        let points: Vec<_> = cloud
            .nodes
            .iter()
            .map(|&[x, y, z, m]| {
                let (s, c) = 0.38f32.sin_cos();
                let (v, u) = 0.54f32.sin_cos();
                let b = c * z - s * x;
                let depth = b * u + y * v;
                let q = 1. / (1. - 0.28 * depth);
                let tint = if m < 0. {
                    [0.14, 0.16, 0.21]
                } else {
                    color(cloud.hue + 0.105 * z + 0.052 * x)
                };
                (
                    mid + cx + r * (c * x + s * z) * q,
                    mid + cy + r * (y * u - b * v) * q,
                    depth,
                    tint,
                    scale * m * (1. + depth * 0.28) * q,
                    q,
                )
            })
            .collect();
        queue.extend(
            points
                .iter()
                .enumerate()
                .map(|(i, p)| (p.2, layer, i, None)),
        );
        for (i, &(a, b, _)) in cloud.edges.iter().enumerate() {
            let pa = points[a];
            let pb = points[b];
            let count = ((pa.2 - pb.2).abs() * 16.).ceil().max(1.) as usize;
            for k in 0..count {
                let m = (k as f32 + 0.5) / count as f32;
                let wa = (1. - m) / pa.5;
                let wb = m / pb.5;
                queue.push((
                    (pa.2 * wa + pb.2 * wb) / (wa + wb),
                    layer,
                    i,
                    Some((k, count)),
                ));
            }
        }
        layers.push(points);
    }
    queue.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    for (_, layer, index, part) in queue {
        let points = &layers[layer];
        let cloud = &clouds[layer];
        if let Some((k, count)) = part {
            let (a, b, w) = cloud.edges[index];
            let (x, y, _, c, ..) = points[a];
            let (u, v, _, d, ..) = points[b];
            let steps = ((x - u).hypot(y - v) * 1.3).ceil().max(1.) as usize;
            for i in k * steps / count..(k + 1) * steps / count {
                let t = i as f32 / steps as f32;
                let tint = mix(c, d, t);
                let bend = 0.18 * t * (1. - t);
                let px = x + (u - x) * t - (v - y) * bend;
                let py = y + (v - y) * t + (u - x) * bend;
                canvas.glow(px, py, 1.5 + w.sqrt() * 0.6, tint, 0.068 * w.sqrt(), 0.);
                canvas.glow(px, py, 6., tint, 0.002 * w.sqrt(), 0.);
            }
        } else {
            let (x, y, _, c, r, _) = points[index];
            if r < 0. {
                canvas.glow(x, y, -r * 1.6, c, 1.1, 0.);
                continue;
            }
            canvas.glow(x, y, r * 10., c, 0.009, 0.);
            canvas.glow(x, y, r * 4., c, 0.087, 0.);
            canvas.glow(x, y, r * 1.6, c, 1.15, 0.5);
            canvas.glow(x, y, r * 0.88, [1.; 3], 0.33, 0.);
        }
    }
    canvas
        .0
        .into_iter()
        .flatten()
        .map(|v| ((1. - (-v).exp()).sqrt() * 214.) as u8)
        .collect()
}
fn jpeg(clouds: &[Cloud]) -> Option<Vec<u8>> {
    let rgb = render(clouds);
    audio::ffmpeg(
        &rgb,
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            "768x768",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-map_metadata",
            "-1",
            "-q:v",
            "2",
            "-f",
            "mjpeg",
            "pipe:1",
        ],
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_message_and_chat_survives_the_old_display_limits() {
        let meshes = (0..97)
            .map(|i| Mesh {
                hue: i as f32 / 97.,
                active: 1,
                faded: if i == 0 { 8192 } else { 0 },
                topology: Topology {
                    seeds: vec![1],
                    edges: vec![],
                    affinities: vec![],
                },
            })
            .collect();
        let clouds = layout(meshes);
        assert_eq!(clouds.len(), 97);
        assert_eq!(clouds.iter().map(|c| c.nodes.len()).sum::<usize>(), 8289);
    }
    use super::*;
    use crate::{
        retention::Change,
        signal::{Message, Quote},
    };

    fn sample_topology(weight: f64, semantic: f64) -> Topology {
        Topology {
            seeds: vec![0x1de5353433421, 0x923145679afc0dd1, 0x4987612401234567],
            affinities: vec![],
            edges: vec![PortraitEdge {
                a: 0,
                b: 2,
                weight,
                semantic,
            }],
        }
    }

    #[test]
    fn independent_forces_and_stronger_links_reduce_separation() {
        let gap = |t: &Topology, topics| {
            let p = settle(t, topics);
            distance(p[0], p[2])
        };
        let topic = sample_topology(1., 1.);
        let quote = sample_topology(3., 0.);
        let unrelated = gap(&topic, false);
        assert!(gap(&topic, true) < unrelated);
        assert!(gap(&quote, true) < gap(&topic, true));
        assert_eq!(settle(&quote, true), settle(&quote, false));
        let mut participant = sample_topology(0., 0.);
        participant.affinities.push((vec![0, 2], 0.5));
        assert!(gap(&participant, false) < unrelated);
        let mut reversed = sample_topology(3., 0.);
        reversed.edges[0].a = 2;
        reversed.edges[0].b = 0;
        assert_eq!(settle(&quote, false), settle(&reversed, false));
    }

    #[test]
    fn graph_positions_are_independent_of_storage_order() {
        let render = |swap| {
            let mut topology = sample_topology(3., 0.);
            topology.edges.push(PortraitEdge {
                a: 1,
                b: 2,
                weight: 1.,
                semantic: 1.,
            });
            if swap {
                topology.seeds.swap(0, 1);
                topology.edges[0].a = 1;
                topology.edges[1].a = 0;
            }
            let mut c = project_mesh(Mesh {
                active: 3,
                faded: 0,
                hue: 0.2,
                topology,
            });
            if swap {
                c.nodes.swap(0, 1);
            }
            c.nodes
        };
        assert_eq!(render(false), render(true));
    }

    #[test]
    fn reciprocal_mentions_attract_without_creating_reply_edges() {
        let mut archive = Archive::default();
        for (i, (sender, recipient)) in [
            ("alice", "bob"),
            ("bob", "alice"),
            ("carol", ""),
            ("alice", ""),
        ]
        .into_iter()
        .enumerate()
        {
            archive.insert(
                "g",
                Message {
                    timestamp: i as i64 + 1,
                    group_id: Some("g".into()),
                    sender: sender.into(),
                    mentions: if recipient.is_empty() {
                        vec![]
                    } else {
                        vec![crate::signal::Mention {
                            name: recipient.into(),
                            uuid: recipient.into(),
                        }]
                    },
                    ..Default::default()
                },
            );
        }
        let t = archive.graph("g").topology(retention::now());
        assert!(t.edges.is_empty());
        assert!(t.affinities.iter().any(|(ids, _)| ids == &[0, 1]));
        assert!(t.affinities.iter().any(|(ids, _)| ids == &[0, 3]));
        assert!(t.affinities.iter().any(|(ids, _)| ids == &[0, 1, 3]));
        assert!(!t.affinities.iter().any(|(ids, _)| ids.contains(&2)));
    }

    #[test]
    fn portrait_fades_then_recalls_only_the_explicit_branch_and_drops_deleted_points() {
        let mut archive = Archive::default();
        let chat = "private-chat-id";
        let quote = Quote {
            id: 1,
            author: "private-author".into(),
            text: "never export this".into(),
        };
        let message = |timestamp| Message {
            sender: quote.author.clone(),
            timestamp,
            text: quote.text.clone(),
            ..Default::default()
        };
        archive.insert(chat, message(1));
        archive.insert(chat, message(2));
        archive.forget(chat);
        let grey = layout(snapshot(&archive, "secret"));
        assert_eq!(grey[0].nodes.len(), 2);
        assert!(grey[0].nodes.iter().all(|n| n[3] < 0.));
        archive.insert(
            chat,
            Message {
                quote: Some(quote.clone()),
                ..message(3)
            },
        );
        archive.insert("second", message(4));
        let clouds = layout(snapshot(&archive, "secret"));
        assert_eq!(clouds[0].hue, grey[0].hue);
        assert_ne!(clouds[0].hue, clouds[1].hue);
        assert_eq!(clouds[0].nodes.iter().filter(|n| n[3] < 0.).count(), 1);
        assert_eq!(clouds[0].edges.len(), 1);
        let payload = serde_json::to_string(&clouds).unwrap();
        assert_eq!(
            payload,
            serde_json::to_string(&layout(snapshot(&archive, "secret"))).unwrap()
        );
        for private in [chat, "secret", &quote.author, &quote.text] {
            assert!(!payload.contains(private));
        }
        archive.change(chat, Change::Delete(quote));
        let after = layout(snapshot(&archive, "secret"));
        assert_eq!(after[0].nodes.len(), 2);
        assert!(after[0].edges.is_empty());
    }
}
