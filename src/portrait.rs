//! Text-free view of the live graph. The worker receives only coloured, densely
//! renumbered meshes, never a Graph, a message, the state key or a chat ID.
use crate::{
    audio, crypto,
    graph::{self, Archive, PortraitEdge},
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
    edges: Vec<PortraitEdge>,
}
#[derive(Serialize)]
struct Cloud {
    accent: Point,
    paint: Vec<Point>,
    hue: f32,
    total: usize,
    center: Point,
    anchors: Vec<Point>,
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
                        retry = jpeg(&ribbons);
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
            edges: g.topology(now),
        });
    }
    meshes.sort_by(|a, b| a.hue.total_cmp(&b.hue));
    meshes
}

// Equilibrium of semantic springs. One unit of evidence (a full related_to
// link) balances the anchor. Quotes/mentions enter the retrieval coordinates,
// never this force. Solve simultaneously so node order cannot bias the result.
fn attract(anchors: &[Point], adj: &[Vec<(usize, f64, f64)>]) -> Vec<Point> {
    let mut p = anchors.to_vec();
    let mut next = p.clone();
    for _ in 0..128 {
        let mut change = 0f32;
        for (i, links) in adj.iter().enumerate() {
            let mut sum = anchors[i];
            let mut mass = 1.;
            for &(j, _, semantic) in links {
                let w = semantic as f32;
                mass += w;
                for (v, x) in sum.iter_mut().zip(p[j]) {
                    *v += w * x;
                }
            }
            next[i] = sum.map(|x| x / mass);
            change = change.max(distance(p[i], next[i]));
        }
        std::mem::swap(&mut p, &mut next);
        if change < 0.0001 {
            break;
        }
    }
    p
}

// Frame around the median. A robust scale keeps one unusually distant
// branch from compressing all the others into a single pixel.
fn frame(points: &mut [Point]) {
    for axis in 0..3 {
        let mut values: Vec<_> = points.iter().map(|p| p[axis]).collect();
        values.sort_by(f32::total_cmp);
        let mid = values[values.len() / 2];
        let spread = values[values.len() * 3 / 4] - values[values.len() / 4];
        let scale = if spread > 0. { spread * 0.25 } else { 1. };
        let mut peak = 0f32;
        for p in points.iter_mut() {
            p[axis] = ((p[axis] - mid) / scale).asinh();
            peak = peak.max(p[axis].abs());
        }
        if peak > 0. {
            for p in points.iter_mut() {
                p[axis] /= peak;
            }
        }
    }
    let extent = points
        .iter()
        .map(|&p| distance(p, [0.; 3]))
        .fold(0.01f32, f32::max);
    for p in points {
        *p = p.map(|x| x / extent);
    }
}

fn project_mesh(mesh: Mesh, total: usize) -> Cloud {
    let n = mesh.active;
    let mut adj = vec![vec![]; n];
    for &PortraitEdge {
        a,
        b,
        weight,
        semantic,
    } in &mesh.edges
    {
        adj[a].push((b, weight, semantic));
        adj[b].push((a, weight, semantic));
    }
    let mut focus = vec![false; n];
    let mut proximity = vec![0.; n];
    let mut rank = 0;
    graph::walk(
        n.checked_sub(1).into_iter(),
        |i| adj[i].iter().map(|&(j, w, _)| (j, w)),
        |cost, i, _| {
            proximity[i] = 1. / (1. + cost as f32 / 1e6);
            focus[i] = rank <= graph::NEIGHBORS;
            rank += 1;
            true
        },
    );
    let mut anchors: Vec<Point> = adj
        .iter()
        .enumerate()
        .map(|(i, links)| {
            let strength = links.iter().map(|e| e.1).sum::<f64>();
            let semantic = links.iter().map(|e| e.2).sum::<f64>();
            let share = if strength > 0. {
                semantic / strength
            } else {
                0.
            };
            [share as f32, -strength.ln_1p() as f32, proximity[i]]
        })
        .collect();
    // Scale each real measurement to the same range; constant axes stay flat.
    for k in 0..3 {
        let lo = anchors.iter().map(|p| p[k]).fold(f32::INFINITY, f32::min);
        let hi = anchors
            .iter()
            .map(|p| p[k])
            .fold(f32::NEG_INFINITY, f32::max);
        for a in &mut anchors {
            a[k] = if hi > lo {
                2. * (a[k] - lo) / (hi - lo) - 1.
            } else {
                0.
            };
        }
    }
    let mut positions = attract(&anchors, &adj);
    // Forgotten nodes have no live retrieval coordinates. Draw only their count
    // on a separate grey baseline, never as inferred participants in the graph.
    for i in 0..mesh.faded {
        let p = [
            (2 * i + 1) as f32 / mesh.faded as f32 - 1.,
            if n > 0 { 1.15 } else { 0. },
            0.,
        ];
        positions.push(p);
        anchors.push(p);
    }
    let (accent, paint) = palette(mesh.hue, total, &anchors, &focus);
    positions.append(&mut anchors);
    frame(&mut positions);
    let anchors = positions.split_off(positions.len() / 2);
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
        anchors,
        nodes,
        edges: mesh
            .edges
            .into_iter()
            .map(|e| (e.a, e.b, e.weight as f32))
            .collect(),
    }
}

// Downsample only after retrieval and semantic forces were evaluated within
// each chat. A colour bin is a display layer; it never creates cross-chat links.
fn layers(meshes: Vec<Mesh>) -> Vec<Cloud> {
    let total = meshes.iter().map(|m| m.active + m.faded).sum::<usize>();
    let stride = total.div_ceil(8192).max(1);
    let density = meshes.len() > 96;
    let mut layers = std::collections::BTreeMap::new();
    let mut offset = 0;
    for (index, mesh) in meshes.into_iter().enumerate() {
        let id = if density {
            (mesh.hue * 96.) as usize
        } else {
            index
        };
        let mut c = project_mesh(mesh, total);
        let first = if density {
            (stride - offset % stride) % stride
        } else {
            (c.total - 1) % stride
        };
        offset += c.total;
        if stride > 1 {
            // Sample across the measured geometry, not the arrival sequence.
            let mut order: Vec<_> = (0..c.total).collect();
            order.sort_by(|&a, &b| {
                c.nodes[a]
                    .partial_cmp(&c.nodes[b])
                    .unwrap()
                    .then_with(|| c.anchors[a].partial_cmp(&c.anchors[b]).unwrap())
            });
            let mut indices = vec![None; c.total];
            let mut sampled = Vec::new();
            for i in order.into_iter().skip(first).step_by(stride) {
                indices[i] = Some(sampled.len());
                sampled.push(i);
            }
            c.edges.retain_mut(|(i, j, _)| {
                let (Some(a), Some(b)) = (indices[*i], indices[*j]) else {
                    return false;
                };
                *i = a;
                *j = b;
                true
            });
            c.nodes = sampled.iter().map(|&i| c.nodes[i]).collect();
            c.anchors = sampled.iter().map(|&i| c.anchors[i]).collect();
            c.paint = sampled.iter().map(|&i| c.paint[i]).collect();
        }
        if density {
            c.edges.clear();
        }
        match layers.entry(id) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(c);
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let layer: &mut Cloud = e.get_mut();
                layer.total += c.total;
                layer.nodes.extend(c.nodes);
                layer.anchors.extend(c.anchors);
                layer.paint.extend(c.paint);
            }
        }
    }
    layers
        .into_values()
        .filter(|c| !c.nodes.is_empty())
        .collect()
}
fn distance(a: Point, b: Point) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

// Pack chat spheres without inventing edges between conversations.
fn layout(meshes: Vec<Mesh>) -> Vec<Cloud> {
    let mut layers = layers(meshes);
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
// magnitude. Count actual messages rather than the sampled display points.
fn palette(key: f32, total: usize, nodes: &[Point], focus: &[bool]) -> (Point, Vec<Point>) {
    let spread = ((total as f32).log10() - 3.).clamp(0., 4.) / 4.;
    let pigment = |base: f32, offset: f32, low: f32, high: f32| {
        let h = base + (key - 0.5) * (0.035 + 0.965 * spread) + offset * spread;
        [0., 4., 2.].map(|shift| {
            let v = ((h * 6. + shift).rem_euclid(6.) - 3.).abs() - 1.;
            low + (high - low) * v.clamp(0., 1.)
        })
    };
    let accent = pigment(0.135, 0., 39., 246.);
    let mut strengths: Vec<_> = nodes[..focus.len()].iter().map(|p| -p[1]).collect();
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
                    strengths.partition_point(|&s| s < -y) as f32 / strengths.len() as f32;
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
        // Sweep across the semantic-share / strength plane. A point at the
        // centre has no preferred direction and contributes equally all around.
        for (k, sample) in profile.iter_mut().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * k as f64 / SAMPLES as f64).sin_cos();
            for (side, xyz) in sample.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let mut sum = [0f64; 3];
                let mut norm = 0.;
                for (node, anchor) in cloud.nodes.iter().zip(&cloud.anchors) {
                    let p = if side == 0 { &node[..3] } else { &anchor[..] };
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

// Supersample the linework before encoding to keep folds clean at icon size.
fn jpeg(ribbons: &[Ribbon]) -> Option<Vec<u8>> {
    const SIZE: usize = 1536;
    let mid = SIZE as f32 / 2.;
    let mut pixels = vec![[7u8, 7, 10]; SIZE * SIZE];
    let points = ribbons.iter().flat_map(|r| &r.path);
    let center = |axis: usize| {
        let values = points.clone().map(|p| p[axis] as f32);
        (values.clone().fold(0., f32::min) + values.fold(0., f32::max)) * 0.5
    };
    let (cx, cy) = (center(0), center(1));
    let radius = points
        .map(|p| (p[0] as f32 - cx).hypot(p[1] as f32 - cy))
        .fold(1., f32::max);
    let scale = 0.86 * mid / radius;
    let project = |p: &[i16; 6]| {
        [
            mid + (p[0] as f32 - cx) * scale,
            mid + (p[1] as f32 - cy) * scale,
        ]
    };
    for ribbon in ribbons {
        let ink = ribbon.ink.map(|c| c as u8);
        let mut a = project(&ribbon.path[SAMPLES - 1]);
        for p in &ribbon.path {
            let b = project(p);
            let steps = ((a[0] - b[0]).hypot(a[1] - b[1]) * 1.5).ceil().max(1.) as usize;
            for k in 0..steps {
                let t = k as f32 / steps as f32;
                let [x, y] = std::array::from_fn(|i| a[i] + t * (b[i] - a[i]));
                for j in y as usize - 2..=y as usize + 2 {
                    for i in x as usize - 2..=x as usize + 2 {
                        if (i as f32 - x).powi(2) + (j as f32 - y).powi(2) <= 3.6 {
                            pixels[j * SIZE + i] = ink;
                        }
                    }
                }
            }
            a = b;
        }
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
    use super::*;
    use crate::{
        retention::Change,
        signal::{Message, Quote},
    };

    #[test]
    fn semantic_pull_changes_geometry_independently_of_retrieval_weight() {
        let plot = |semantic| {
            project_mesh(
                Mesh {
                    active: 3,
                    faded: 0,
                    hue: 0.5,
                    edges: vec![PortraitEdge {
                        a: 0,
                        b: 2,
                        weight: 3.,
                        semantic,
                    }],
                },
                3,
            )
        };
        let quote = plot(0.);
        let topic = plot(1.);
        assert_eq!(quote.anchors[0][0], quote.anchors[1][0]);
        assert!(topic.anchors[0][0] > topic.anchors[1][0]);
        assert_eq!(quote.nodes[0][2], quote.anchors[0][2]);
        assert!(topic.nodes[2][2] - topic.nodes[0][2] < topic.anchors[2][2] - topic.anchors[0][2]);
        assert_eq!(topic.nodes[1][0], topic.anchors[1][0]);
        assert_eq!(topic.paint, quote.paint);
        assert_eq!(topic.paint[0], topic.accent);
        assert_ne!(topic.paint[1], topic.accent);
    }

    #[test]
    fn contour_is_independent_of_storage_order_for_the_same_retrieval_seed() {
        let render = |a, b| {
            let cloud = project_mesh(
                Mesh {
                    active: 3,
                    faded: 0,
                    hue: 0.2,
                    edges: vec![
                        PortraitEdge {
                            a,
                            b: 2,
                            weight: 3.,
                            semantic: 0.,
                        },
                        PortraitEdge {
                            a: b,
                            b: 2,
                            weight: 1.,
                            semantic: 1.,
                        },
                    ],
                },
                3,
            );
            serde_json::to_string(&contours(&[cloud])).unwrap()
        };
        assert_eq!(render(0, 1), render(1, 0));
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
