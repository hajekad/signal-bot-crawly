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
        let a = TAU * i as f32 / mesh.faded as f32;
        let p = [a.cos(), a.sin(), 0.];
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
    for cloud in &mut clouds {
        cloud.center = cloud.center.map(|v| v / extent);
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

// One projected mark per message. Resolve overlaps in screen space only;
// neither the force simulation nor the viewer inherits the icon's spacing.
struct Dot {
    x: f32,
    y: f32,
    r: f32,
    ink: Point,
}
fn dots(cloud: &Cloud) -> Vec<Dot> {
    let [ox, oy, size] = cloud.center;
    let size = size * (size * 1.6).clamp(0.58, 1.);
    let extent = cloud
        .nodes
        .iter()
        .map(|p| p[0].hypot(p[1]))
        .fold(0.01f32, f32::max);
    let unit = (size * 0.31 / (cloud.total as f32).sqrt()).min(0.062);
    let mut dots: Vec<_> = cloud
        .nodes
        .iter()
        .zip(&cloud.paint)
        .map(|(&[x, y, z, m], &ink)| {
            let r = unit * (0.62 + 0.23 * m.abs().min(5.)) * (1. + 0.26 * z);
            let ink = if m > 0. && ink[2] > ink[0] {
                mix(ink, [144., 107., 255.], 0.46 * (1. - ink[0] / 255.))
            } else {
                ink
            };
            Dot {
                x: ox + size * x / extent,
                y: oy + size * y / extent,
                r,
                ink: ink.map(|v| v * (0.99 + 0.12 * z)),
            }
        })
        .collect();
    // Only the icon needs a gutter. Use local buckets for dense graphs.
    let cell = unit * 6.;
    let mut grid = std::collections::HashMap::<(i32, i32), Vec<usize>>::new();
    for _ in 0..12 {
        grid.clear();
        let mut moved = false;
        for i in 0..dots.len() {
            let (prev, rest) = dots.split_at_mut(i);
            let a = &mut rest[0];
            let (x, y) = ((a.x / cell).floor() as i32, (a.y / cell).floor() as i32);
            for u in x - 1..=x + 1 {
                for v in y - 1..=y + 1 {
                    for &j in grid.get(&(u, v)).into_iter().flatten() {
                        let b = &mut prev[j];
                        let dx = a.x - b.x;
                        let dy = a.y - b.y;
                        let d = dx.hypot(dy);
                        let gap = 1.38 * (a.r + b.r) - d;
                        if gap > 0.00001 {
                            let (sx, sy) = if d > 0. {
                                (dx / d, dy / d)
                            } else {
                                (i as f32 * 2.4).sin_cos()
                            };
                            a.x += sx * gap * 0.5;
                            a.y += sy * gap * 0.5;
                            b.x -= sx * gap * 0.5;
                            b.y -= sy * gap * 0.5;
                            moved = true;
                        }
                    }
                }
            }
            grid.entry((x, y)).or_default().push(i);
        }
        if !moved {
            break;
        }
    }
    dots
}

fn jpeg(clouds: &[Cloud]) -> Option<Vec<u8>> {
    const SIZE: usize = 1536;
    let mid = SIZE as f32 / 2.;
    let mut pixels = vec![[8u8, 7, 15]; SIZE * SIZE];
    let mut layers: Vec<_> = clouds.iter().map(dots).collect();
    // Fit the projected outlines together, rather than spending the icon's
    // limited area on the empty corners of three-dimensional bounding boxes.
    if layers.iter().map(Vec::len).sum::<usize>() < 2048 {
        for (i, cloud) in clouds.iter().enumerate().skip(1) {
            let (placed, rest) = layers.split_at_mut(i);
            let [x, y, _] = cloud.center;
            let (dx, dy) = (x / 64., y / 64.);
            for _ in 0..64 {
                if rest[0].iter().any(|a| {
                    placed
                        .iter()
                        .flatten()
                        .any(|b| (a.x - dx - b.x).hypot(a.y - dy - b.y) < a.r + b.r + 0.045)
                }) {
                    break;
                }
                for p in &mut rest[0] {
                    p.x -= dx;
                    p.y -= dy;
                }
            }
        }
    }
    let points = layers.iter().flatten();
    let center = |f: fn(&Dot) -> f32| {
        (points.clone().map(f).fold(0., f32::min) + points.clone().map(f).fold(0., f32::max)) * 0.5
    };
    let (cx, cy) = (center(|p| p.x), center(|p| p.y));
    for p in layers.iter_mut().flatten() {
        p.x -= cx;
        p.y -= cy;
    }
    let extent = layers
        .iter()
        .flatten()
        .map(|p| p.x.hypot(p.y) + p.r)
        .fold(0.25f32, f32::max);
    let scale = mid * 0.93 / extent;
    for p in layers.iter_mut().flatten() {
        p.x = mid + p.x * scale;
        p.y = mid + p.y * scale;
        p.r = (p.r * scale).max(0.8);
    }
    let mut disk = |x: f32, y: f32, r: f32, ink: Point, alpha: f32| {
        for j in (y - r - 1.) as usize..=((y + r + 1.) as usize).min(SIZE - 1) {
            for i in (x - r - 1.) as usize..=((x + r + 1.) as usize).min(SIZE - 1) {
                let a = alpha * (r + 0.5 - (x - i as f32).hypot(y - j as f32)).clamp(0., 1.);
                if a > 0. {
                    let pixel = &mut pixels[j * SIZE + i];
                    *pixel = mix(pixel.map(f32::from), ink, a).map(|v| v as u8);
                }
            }
        }
    };
    // Translucent violet filaments. Stronger relations get more pigment;
    // crossings accumulate naturally, with clear space around each node.
    for (cloud, points) in clouds.iter().zip(&layers) {
        for &(i, j, w) in &cloud.edges {
            let a = &points[i];
            let b = &points[j];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let steps = dx.hypot(dy).ceil().max(1.) as usize;
            let strength = (w / 3.).min(1.);
            let width = (0.88 + strength * 0.68) * (cloud.center[2] * 2.).clamp(0.8, 1.);
            for k in 0..steps {
                let t = k as f32 / steps as f32;
                let bend = t * (1. - t) * 0.20 / (1. + w);
                let ink = mix([145., 109., 255.], mix(a.ink, b.ink, t), 0.38);
                disk(
                    a.x + dx * t - dy * bend,
                    a.y + dy * t + dx * bend,
                    width,
                    ink,
                    0.10 + 0.085 * strength,
                );
            }
        }
    }
    for p in layers.iter().flatten() {
        disk(p.x, p.y, p.r * 1.22, [8., 7., 15.], 0.94);
        disk(p.x, p.y, p.r, p.ink, 1.);
    }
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
        assert_eq!(dots(&clouds[0]).len(), 8193);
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
