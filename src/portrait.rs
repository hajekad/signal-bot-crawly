//! Text-free view of the live graph. The worker receives only coloured, densely
//! renumbered meshes, never a Graph, a message, the state key or a chat ID.
use crate::{
    audio, crypto,
    graph::{self, Archive, PortraitEdge, Topology},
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
    accent: Point,
    paint: Vec<Point>,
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
                        let ribbons = contours(&clouds);
                        let html = include_str!("portrait.html")
                            .replace("__RIBBONS__", &serde_json::to_string(&ribbons).unwrap())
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

fn project_mesh(mesh: Mesh, total: usize) -> Cloud {
    let n = mesh.active;
    let mut adj = vec![vec![]; n];
    for &PortraitEdge { a, b, weight, .. } in &mesh.topology.edges {
        adj[a].push((b, weight));
        adj[b].push((a, weight));
    }
    let mut focus = vec![false; n];
    let mut rank = 0;
    graph::walk(
        n.checked_sub(1).into_iter(),
        |i| adj[i].iter().copied(),
        |_, i, _| {
            focus[i] = rank <= graph::NEIGHBORS;
            rank += 1;
            true
        },
    );
    // Retrieval focus colours the inspector; no privileged seed pulls the
    // layout toward a fixed location. Only forces determine relative positions.
    let strengths: Vec<f32> = adj
        .iter()
        .map(|links| links.iter().map(|e| e.1 as f32).sum())
        .collect();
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
    let (accent, paint) = palette(mesh.hue, total, &positions, &focus, &strengths);
    let nodes = positions
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let [x, y, z] = p;
            let radius = if i < n {
                (1. + adj[i].len() as f32).sqrt()
            } else {
                -1.
            };
            [x, y, z, radius]
        })
        .collect();
    Cloud {
        hue: mesh.hue,
        accent,
        total: n + mesh.faded,
        paint,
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
    let total = meshes.iter().map(|m| m.active + m.faded).sum();
    let mut layers: Vec<_> = meshes.into_iter().map(|m| project_mesh(m, total)).collect();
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

// Expand two narrow hue bands into the full wheel over four orders of
// magnitude. Each message contributes one point.
fn palette(
    key: f32,
    total: usize,
    nodes: &[Point],
    focus: &[bool],
    strength: &[f32],
) -> (Point, Vec<Point>) {
    let spread = ((total as f32).log10() - 3.).clamp(0., 4.) / 4.;
    let pigment = |base: f32, offset: f32, low: f32, high: f32| {
        let h = base + (key - 0.5) * (0.035 + 0.965 * spread) + offset * spread;
        [0., 4., 2.].map(|shift| {
            let v = ((h * 6. + shift).rem_euclid(6.) - 3.).abs() - 1.;
            low + (high - low) * v.clamp(0., 1.)
        })
    };
    let accent = pigment(0.135, 0., 39., 246.);
    let mut strengths = strength.to_vec();
    strengths.sort_by(f32::total_cmp);
    let paint = nodes
        .iter()
        .enumerate()
        .map(|(i, &[x, y, z])| {
            if i >= focus.len() {
                return [72., 72., 76.];
            }
            let offset = (x + y + z) / 3.;
            if focus[i] {
                pigment(0.135, offset, 39., 246.)
            } else {
                let percentile =
                    strengths.partition_point(|&s| s < strength[i]) as f32 / strengths.len() as f32;
                mix(
                    pigment(0.744, offset, 50., 125.),
                    [248., 248., 245.],
                    percentile,
                )
            }
        })
        .collect();
    (accent, paint)
}
// A ribbon is a polar rendering of one chat, not another set of graph edges.
// Each sample holds the same contour with and without semantic attraction.
#[derive(Serialize)]
struct Ribbon {
    layer: usize,
    ink: Point,
    path: Vec<[i16; 6]>,
}
const SAMPLES: usize = 192;
fn contours(clouds: &[Cloud]) -> Vec<Ribbon> {
    let mut result = Vec::new();
    let mass = clouds.iter().map(|c| (c.total as f32).sqrt()).sum::<f32>();
    let total = clouds.iter().map(|c| c.total).sum::<usize>();
    let spread = ((total as f32).log10() - 3.).clamp(0., 4.) / 4.;
    let mut start = 0.;
    for (layer, cloud) in clouds.iter().enumerate() {
        let share = (cloud.total as f32).sqrt() / mass;
        let lines = (46. * share).round().max(1.) as usize;
        let mut profile = [[0f32; 6]; SAMPLES];
        // Sweep across the camera projection of the settled cloud. A point at the
        // centre has no preferred direction and contributes equally all around.
        for (k, sample) in profile.iter_mut().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * k as f64 / SAMPLES as f64).sin_cos();
            for (side, xyz) in sample.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let mut sum = [0f64; 3];
                let mut norm = 0.;
                for (node, base) in cloud.nodes.iter().zip(&cloud.structural) {
                    let p = if side == 0 { &node[..3] } else { &base[..] };
                    let alignment = cos * p[0] as f64 + sin * p[1] as f64;
                    let weight = (7. * alignment).exp() * node[3].abs() as f64;
                    norm += weight;
                    for axis in 0..3 {
                        sum[axis] += weight * p[axis] as f64;
                    }
                }
                xyz.copy_from_slice(&sum.map(|v| (v / norm) as f32));
            }
        }
        let dormant =
            cloud.nodes.iter().filter(|n| n[3] < 0.).count() as f32 / cloud.nodes.len() as f32;
        let tint = mix(
            [62. + cloud.hue * 22., 40., 110. + cloud.hue * 20.],
            cloud.accent,
            spread,
        );
        let dim = (dormant * lines as f32).ceil() as usize;
        for line in 0..lines {
            let fraction = start + share * (line as f32 + 0.5) / lines as f32;
            let v = 2. * fraction - 1.;
            let ink = if line + dim >= lines {
                [66., 65., 71.]
            } else if result.is_empty() {
                cloud.accent
            } else {
                mix([237., 236., 232.], tint, fraction)
            };
            let path = profile
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let a = TAU * i as f32 / SAMPLES as f32 + v * 0.85;
                    let (sin, cos) = a.sin_cos();
                    let fold = |x: f32, y: f32, z: f32| {
                        let radius = 1. + 0.22 * v + 0.16 * y + 0.13 * z;
                        let height =
                            0.33 * (2. * a + 0.8 * v).sin() + 0.25 * v + 0.52 * y - 0.26 * x;
                        let u = radius * cos + 0.14 * v + 0.13 * x;
                        let w = 0.69 * radius * sin + 0.67 * height;
                        [
                            0.94 * u + 0.34 * w,
                            0.94 * w - 0.34 * u,
                            0.69 * height - 0.67 * radius * sin,
                        ]
                    };
                    let [x, y, z] = fold(p[0], p[1], p[2]);
                    let [a, b, c] = fold(p[3], p[4], p[5]);
                    [x, y, z, a, b, c].map(|n| (n * 10000.).round() as i16)
                })
                .collect();
            result.push(Ribbon { layer, ink, path });
        }
        start += share;
    }
    result
}

mod glass {
    use super::*;
    // Depth-composited graph junctions. Each blade is a single curved sheet, sampled
    // across its short axis. Resolve the transparent fragments one scan band at a time.
    pub(super) struct Sheet {
        p: Point,
        axis: Point,
        width: f32,
        bend: f32,
        phase: f32,
        dye: Point,
        alpha: f32,
        link: bool,
    }

    pub(super) fn geometry(clouds: &[Cloud]) -> (Vec<Sheet>, f32) {
        let n = clouds.iter().map(|c| c.nodes.len()).sum::<usize>().max(1) as f32;
        let mut sheets = Vec::new();
        let mut extent = 0.01f32;
        for cloud in clouds {
            let [cx, cy, r] = cloud.center;
            // Match the viewer's initial camera. Depth comes from the same
            // rotation as the screen coordinates, not the order of the records.
            let mut angles = Vec::new();
            let points: Vec<Point> = cloud
                .nodes
                .iter()
                .map(|&[x, y, z, _]| {
                    let (s, c) = 0.38f32.sin_cos();
                    let (v, u) = 0.54f32.sin_cos();
                    let b = c * z - s * x;
                    let depth = b * u + y * v;
                    let q = r / (1. - 0.28 * depth);
                    let (dx, dy) = ((c * x + s * z) * q, (y * u - b * v) * q);
                    angles.push(dy.atan2(dx) + 1.2);
                    [cx + dx, cy + dy, depth]
                })
                .collect();
            // Weighted edge orientation tensor, regularized by the spiral tangent.
            let mut tensor = vec![[0f32; 3]; points.len()];
            let link_alpha = (9. * n.sqrt() / cloud.edges.len().max(1) as f32).clamp(0.035, 0.26);
            for &(i, j, w) in &cloud.edges {
                let (a, b) = (points[i], points[j]);
                let axis: Point = std::array::from_fn(|k| (b[k] - a[k]) * 0.5);
                let [x, y, _] = axis;
                let norm = x * x + y * y;
                if norm < 1e-10 {
                    continue;
                }
                for h in [i, j] {
                    tensor[h][0] += w * (x * x - y * y) / norm;
                    tensor[h][1] += w * 2. * x * y / norm;
                    tensor[h][2] += w;
                }
                sheets.push(Sheet {
                    p: mix(a, b, 0.5),
                    axis,
                    width: 0.,
                    bend: 0.,
                    phase: 0.,
                    dye: [204., 180., 250.],
                    alpha: link_alpha * (1. + w.min(2.) * 0.3),
                    link: true,
                });
            }
            for (i, &p) in points.iter().enumerate() {
                let [xx, xy, weight] = tensor[i];
                let a = angles[i];
                let (s, c) = (2. * a).sin_cos();
                let turn = 0.5 * (xy * c - xx * s).atan2(0.85 * weight + xx * c + xy * s);
                let phase = (p[0] * 9. + p[1] * 13. + p[2] * 7. + cloud.hue * TAU).sin();
                let (s, c) = (a + turn + 0.07 * phase).sin_cos();
                let m = cloud.nodes[i][3];
                let [red, green, blue] = cloud.paint[i];
                let gold = red > blue + 45. && green > blue + 35.;
                let ivory = green > 180. && !gold;
                let dye = if m < 0. {
                    [93., 93., 96.]
                } else if gold {
                    [339., 246., 28.]
                } else if ivory {
                    [279., 259., 226.]
                } else {
                    mix(
                        [88., 33., 214.],
                        [193., 152., 300.],
                        (green / 200.).clamp(0., 1.),
                    )
                };
                let dye = mix(dye, cloud.paint[i], (n.log10() - 3.).clamp(0., 4.) / 4.);
                let strength =
                    (0.76 + 0.085 * m.abs().min(5.) + 0.14 * phase + 0.12 * p[2]).max(0.5);
                let length = 0.22 * (n + 4.).powf(-0.31) * strength;
                let width = 0.175 * (n + 5.).powf(-0.62) * strength;
                let bend = length * (0.24 + 0.11 * phase);
                let axis = [length * c, length * s, length * (0.46 * phase + 0.2)];
                for t in [-1f32, 0., 1.] {
                    let x = p[0] + axis[0] * t - s * bend * t * t;
                    let y = p[1] + axis[1] * t + c * bend * t * t;
                    extent = extent.max(x.hypot(y) + width * (1. - t * t));
                }
                let alpha = if m < 0. {
                    0.24
                } else if gold {
                    0.86
                } else {
                    0.77
                };
                sheets.push(Sheet {
                    p,
                    axis,
                    width,
                    bend,
                    phase,
                    dye,
                    alpha,
                    link: false,
                });
            }
        }
        (sheets, extent)
    }
    pub(super) fn render(clouds: &[Cloud], size: usize) -> Vec<[u8; 3]> {
        let (sheets, extent) = geometry(clouds);
        raster(&sheets, extent, size)
    }
    fn raster(sheets: &[Sheet], extent: f32, size: usize) -> Vec<[u8; 3]> {
        let mid = size as f32 * 0.5;
        let scale = mid * 0.93 / extent;
        let mut image = vec![[0; 3]; size * size];
        let mut bins = vec![Vec::<(f32, Point, f32)>::new(); size * 32];
        for row in (0..size).step_by(32) {
            let end = (row + 32).min(size);
            for sh in sheets {
                let [dx, dy, dz] = sh.axis.map(|v| v * scale);
                let len = dx.hypot(dy);
                let (c, s) = (dx / len, dy / len);
                let [x, y, z] = sh.p.map(|v| mid + v * scale);
                let w = if sh.link {
                    1.14
                } else {
                    (sh.width * scale).max(0.65)
                };
                let b = scale * sh.bend;
                let ry = dy.abs() + c.abs() * (w + b) + 1.;
                if y + ry < row as f32 || y - ry >= end as f32 {
                    continue;
                }
                let rx = dx.abs() + s.abs() * (w + b) + 1.;
                for j in row.max((y - ry) as usize)..end.min((y + ry).ceil() as usize) {
                    let v = j as f32 - y;
                    let mut lo = x - rx;
                    let mut hi = x + rx;
                    if s.abs() > 0.01 {
                        let span = (w + b + 1.) / s.abs();
                        lo = lo.max(x + v * c / s - span);
                        hi = hi.min(x + v * c / s + span);
                    }
                    for i in lo as usize..size.min(hi.ceil() as usize) {
                        let u = i as f32 - x;
                        let t = (u * c + v * s) / len;
                        if t.abs() >= 1. {
                            continue;
                        }
                        let h = if sh.link {
                            w
                        } else {
                            w * (1. - t * t) * (1. - 0.38 * t)
                        };
                        let cross = v * c - u * s - b * t * t;
                        let edge = h - cross.abs();
                        if edge <= -0.5 {
                            continue;
                        }
                        let bin = &mut bins[(j - row) * size + i];
                        let alpha = sh.alpha * (edge + 0.5).min(1.);
                        let depth = z + t * dz;
                        if sh.link {
                            bin.push((depth, sh.dye, alpha));
                            continue;
                        }
                        let q = (cross / h.max(0.5)).clamp(-1., 1.);
                        let fold = q - 0.54 * (3.4 * t + sh.phase).sin();
                        let ridge = 1. / (1. + 85. * fold * fold);
                        let rim = 1. / (1. + edge.max(0.) * 1.6);
                        let light = (0.98 + 0.49 * sh.p[2] - 0.22 * t).clamp(0.36, 1.26);
                        let silk = 0.22 + 0.42 * fold.max(0.) + 0.54 * ridge + 0.65 * rim;
                        let glint = (ridge.powi(4) + rim) * (0.5 + 0.5 * (5. * t + sh.phase).cos());
                        let rgb = sh.dye.map(|v| light * (v * silk + 148. * glint));
                        bin.push((
                            depth + h * (0.66 - q * q),
                            rgb,
                            alpha * (0.72 + 0.28 * q.abs()),
                        ));
                    }
                }
            }
            for (k, bin) in bins[..(end - row) * size].iter_mut().enumerate() {
                bin.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                let mut color = [6., 4., 11.];
                for (depth, rgb, a) in bin.drain(..) {
                    let haze = (0.055 - 0.13 * (depth - mid) / scale).clamp(0., 0.27);
                    color = mix(color, mix(rgb, [24., 12., 44.], haze), a);
                }
                image[row * size + k] = color.map(|v| v as u8);
            }
        }
        image
    }

    #[test]
    fn crossing_link_passes_in_front_then_behind_the_same_node() {
        let blade = Sheet {
            p: [0.; 3],
            axis: [0.8, 0., 0.],
            width: 0.14,
            bend: 0.,
            phase: 0.,
            dye: [100., 50., 20.],
            alpha: 0.9,
            link: false,
        };
        let link = Sheet {
            p: [0.; 3],
            axis: [0.8, 0., 0.8],
            width: 0.,
            bend: 0.,
            phase: 0.,
            dye: [0., 0., 255.],
            alpha: 0.9,
            link: true,
        };
        let mut scene = [blade, link];
        let image = raster(&scene, 1., 128);
        assert!(image[64 * 128 + 88][2] > image[64 * 128 + 40][2]);
        scene.reverse();
        assert_eq!(image, raster(&scene, 1., 128));
    }
}
fn jpeg(clouds: &[Cloud]) -> Option<Vec<u8>> {
    let pixels = glass::render(clouds, 1536);
    let rgb = pixels.into_flattened();
    audio::ffmpeg(
        &rgb,
        &[
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            "1536x1536",
            "-i",
            "pipe:0",
            "-vf",
            "scale=768:768:flags=lanczos",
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
        assert_eq!(glass::geometry(&clouds).0.len(), 8289);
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
    fn contour_is_independent_of_storage_order_for_the_same_retrieval_seed() {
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
            let c = project_mesh(
                Mesh {
                    active: 3,
                    faded: 0,
                    hue: 0.2,
                    topology,
                },
                3,
            );
            serde_json::to_string(&contours(&[c])).unwrap()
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
