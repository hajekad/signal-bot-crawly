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
            [i as f32, -strength.ln_1p() as f32, proximity[i]]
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
            c.edges.retain_mut(|(i, j, _)| {
                if *i % stride != first || *j % stride != first {
                    return false;
                }
                *i /= stride;
                *j /= stride;
                true
            });
            c.nodes = c.nodes.into_iter().skip(first).step_by(stride).collect();
            c.anchors = c.anchors.into_iter().skip(first).step_by(stride).collect();
            c.paint = c.paint.into_iter().skip(first).step_by(stride).collect();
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
const SIZE: usize = 768;
struct Canvas {
    pixels: Vec<Point>,
    depth: Vec<f32>,
}
impl Canvas {
    // Opaque matte spheres and thin tubes. Depth testing keeps the front
    // surface visible at crossings instead of adding light at every overlap.
    fn dot(&mut self, [x, y, z]: Point, r: f32, c: Point, sphere: bool) {
        let area =
            |v: f32| ((v - r - 0.5).max(0.) as usize)..(((v + r + 0.5) as usize + 1).min(SIZE));
        for j in area(y) {
            for i in area(x) {
                let dx = i as f32 - x;
                let dy = j as f32 - y;
                let d = (dx * dx + dy * dy).sqrt();
                let coverage = (r + 0.5 - d).clamp(0., 1.);
                let idx = j * SIZE + i;
                if coverage <= 0. || z < self.depth[idx] {
                    continue;
                }
                let mut shade = 0.78 + 0.30 * z;
                if sphere {
                    let normal = (1. - (d / r).powi(2)).max(0.).sqrt();
                    shade *= 0.42 + 0.68 * (0.78 * normal - (0.38 * dx + 0.49 * dy) / r).max(0.);
                }
                self.pixels[idx] = mix(self.pixels[idx], c.map(|v| v * shade), coverage);
                if coverage >= 0.5 {
                    self.depth[idx] = z;
                }
            }
        }
    }
}
fn jpeg(clouds: &[Cloud]) -> Option<Vec<u8>> {
    let mut canvas = Canvas {
        pixels: vec![[7., 7., 9.]; SIZE * SIZE],
        depth: vec![f32::NEG_INFINITY; SIZE * SIZE],
    };
    let mid = SIZE as f32 / 2.;
    for cloud in clouds {
        let [cx, cy, r] = cloud.center.map(|v| v * mid * 0.85);
        let scale = (r / (cloud.nodes.len() as f32).sqrt() * 0.095).clamp(0.75, 19.);
        let camera = |[x, y, z]: Point| {
            let (s, c) = (0.38f32).sin_cos();
            let (x, z) = (c * x + s * z, c * z - s * x);
            let (s, c) = (0.54f32).sin_cos();
            let (y, z) = (c * y - s * z, c * z + s * y);
            let k = 1. / (1. - 0.38 * z);
            [k * x, k * y, z]
        };
        // Fit the projected silhouette inside Signal's circular crop.
        let projected: Vec<_> = cloud
            .nodes
            .iter()
            .map(|&[x, y, z, _]| camera([x, y, z]))
            .collect();
        let center = |axis: usize| {
            let values = projected.iter().map(|p| p[axis]);
            (values.clone().fold(f32::INFINITY, f32::min)
                + values.fold(f32::NEG_INFINITY, f32::max))
                * 0.5
        };
        let (ox, oy) = (center(0), center(1));
        let radius = projected
            .iter()
            .map(|p| (p[0] - ox).hypot(p[1] - oy))
            .fold(0.01f32, f32::max);
        let project = |p| {
            let [x, y, z] = camera(p);
            [
                mid + cx + r * (x - ox) / radius,
                mid + cy + r * (y - oy) / radius,
                z,
            ]
        };
        for &(a, b, w) in &cloud.edges {
            let [x, y, z, _] = cloud.nodes[a];
            let [u, v, h, _] = cloud.nodes[b];
            let start = [x, y, z];
            let end = [u, v, h];
            let delta = [y - v + h - z, u - x + z - h, v - y + x - u];
            let bend = 0.34 / (1. + w);
            let steps = (distance(start, end) * r * 2.2 / radius).ceil().max(1.) as usize;
            let tint = mix([69., 58., 91.], [149., 146., 158.], (w / 3.).min(1.));
            for i in 0..=steps {
                // Trace from far to near so the fringe of a stroke cannot
                // occlude its centre as it crosses the pixel grid.
                let t = if z < h { i } else { steps - i } as f32 / steps as f32;
                let base = mix(start, end, t);
                let p = project(std::array::from_fn(|k| {
                    base[k] + delta[k] * bend * t * (1. - t)
                }));
                canvas.dot(
                    p,
                    (0.36 + 0.48 * w.sqrt()) / (1. - 0.38 * p[2]),
                    tint,
                    false,
                );
            }
        }
        for (&[x, y, z, m], &c) in cloud.nodes.iter().zip(&cloud.paint) {
            let mut p = project([x, y, z]);
            let radius = scale * m.abs() * (1. + 0.26 * p[2]) / (1. - 0.38 * p[2]);
            p[2] += radius / r;
            canvas.dot(p, radius, c, true);
        }
    }
    let rgb: Vec<_> = canvas
        .pixels
        .into_iter()
        .flatten()
        .map(|v| v as u8)
        .collect();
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
        let span = |c: &Cloud| c.nodes[2][0] - c.nodes[0][0];
        assert_eq!(quote.nodes[0][0], quote.anchors[0][0]);
        assert!(span(&topic) < topic.anchors[2][0] - topic.anchors[0][0]);
        assert_eq!(topic.nodes[1][0], topic.anchors[1][0]);
        assert_eq!(topic.paint, quote.paint);
        assert_eq!(topic.paint[0], topic.accent);
        assert_ne!(topic.paint[1], topic.accent);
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
