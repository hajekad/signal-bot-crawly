//! Text-free view of the live graph. The worker receives only coloured, densely
//! renumbered meshes, never a Graph, a message, the state key or a chat ID.
use crate::{audio, crypto, graph::Archive, retention, rpc};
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
    count: usize,
    faded: usize,
    total: usize,
    edges: Vec<Edge>,
}
#[derive(Serialize)]
struct Cloud {
    hue: f32,
    total: usize,
    center: Point,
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
    const DETAIL: usize = 8192;
    const BINS: usize = 96;
    let total: usize = archive.chats.values().map(|g| g.nodes.len()).sum();
    let stride = total.div_ceil(DETAIL).max(1);
    let density = archive
        .chats
        .values()
        .filter(|g| !g.nodes.is_empty())
        .take(BINS + 1)
        .count()
        > BINS;
    let mut bins = [(0usize, 0usize); BINS];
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
        if density {
            let bin = &mut bins[(hue * BINS as f64) as usize];
            bin.0 += active;
            bin.1 += dormant;
        } else {
            let faded = dormant.div_ceil(stride);
            meshes.push(Mesh {
                hue: hue as f32,
                count: active.div_ceil(stride) + faded,
                faded,
                total: active + dormant,
                edges: g.topology(now, stride),
            });
        }
    }
    for (i, (a, d)) in bins.into_iter().enumerate() {
        if a + d > 0 {
            let faded = d.div_ceil(stride);
            meshes.push(Mesh {
                hue: i as f32 / BINS as f32,
                count: a.div_ceil(stride) + faded,
                faded,
                total: a + d,
                edges: vec![],
            });
        }
    }
    meshes.sort_by(|a, b| a.hue.total_cmp(&b.hue));
    meshes
}

// Spring length is inverse to strength. Repel in 3D, sampling a rotating
// subset for large clouds rather than constructing a quadratic distance matrix.
fn relax(mesh: &Mesh) -> Vec<[f32; 4]> {
    let n = mesh.count;
    let mut p: Vec<Point> = (0..n)
        .map(|i| {
            let z = 1. - 2. * (i as f32 + 0.5) / n as f32;
            let r = (1. - z * z).sqrt();
            let (s, c) = (2.399963 * i as f32).sin_cos();
            [r * c, r * s, z]
        })
        .collect();
    let mut mass = vec![0f32; n];
    for &(a, b, w) in &mesh.edges {
        mass[a] += w;
        mass[b] += w;
    }
    let mut force = vec![[0.; 3]; n];
    let spacing = 1.35 / (n as f32).cbrt();
    for pass in 0..72 {
        for (f, v) in force.iter_mut().zip(&p) {
            *f = v.map(|x| -0.09 * x);
        }
        let samples = n.min(96);
        for i in 0..n {
            for k in 0..samples {
                let j = (i + k * n / samples + pass * 17) % n;
                if i == j {
                    continue;
                }
                let d = distance(p[i], p[j]);
                let gain = 0.16 / (samples as f32 * (d + 0.015).powi(3));
                for axis in 0..3 {
                    force[i][axis] += (p[i][axis] - p[j][axis]) * gain;
                }
            }
        }
        for &(a, b, w) in &mesh.edges {
            let d = distance(p[a], p[b]).max(0.001);
            let gain = (1. - spacing / (0.6 + w.sqrt()) / d) * 0.46 * w;
            for axis in 0..3 {
                let pull = (p[b][axis] - p[a][axis]) * gain;
                force[a][axis] += pull / (1. + mass[a]);
                force[b][axis] -= pull / (1. + mass[b]);
            }
        }
        let step = 0.13 * (1. - pass as f32 / 74.);
        for (v, f) in p.iter_mut().zip(&force) {
            for axis in 0..3 {
                v[axis] += f[axis].clamp(-step, step);
            }
        }
    }
    let extent = p
        .iter()
        .map(|&v| distance(v, [0.; 3]))
        .fold(0.01f32, f32::max);
    let mut nodes: Vec<_> = p
        .iter()
        .zip(&mass)
        .map(|(v, m)| {
            [
                v[0] / extent,
                v[1] / extent,
                v[2] / extent,
                1. + m.ln_1p() * 0.43,
            ]
        })
        .collect();
    if n == 1 {
        nodes[0] = [0., 0., 0., 1.5];
    }
    for v in nodes.iter_mut().skip(n - mesh.faded) {
        v[3] = -v[3];
    }
    nodes
}
fn distance(a: Point, b: Point) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

// Pack chat spheres without inventing edges between conversations.
fn layout(mut meshes: Vec<Mesh>) -> Vec<Cloud> {
    meshes.sort_by_key(|m| std::cmp::Reverse(m.count));
    let mut clouds: Vec<Cloud> = Vec::new();
    let mut lo = [0f32; 2];
    let mut hi = [0f32; 2];
    for mesh in meshes {
        let r = (mesh.count as f32).powf(0.35);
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
        clouds.push(Cloud {
            hue: mesh.hue,
            total: mesh.total,
            center,
            nodes: relax(&mesh),
            edges: mesh.edges,
        });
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

fn color(h: f32) -> Point {
    [0., 4., 2.].map(|shift| {
        let v = ((h * 6. + shift).rem_euclid(6.) - 3.).abs() - 1.;
        0.035 + v.clamp(0., 1.).powi(2)
    })
}
const SIZE: usize = 768;
struct Canvas(Vec<Point>);
impl Canvas {
    fn glow(&mut self, x: f32, y: f32, r: f32, c: Point, energy: f32) {
        let area = |v: f32| ((v - r).max(0.) as usize)..(((v + r) as usize + 1).min(SIZE));
        for j in area(y) {
            for i in area(x) {
                let d = ((i as f32 - x).powi(2) + (j as f32 - y).powi(2)) / (r * r);
                if d >= 1. {
                    continue;
                }
                let pix = &mut self.0[j * SIZE + i];
                let a = energy * (1. - d).powi(3);
                for k in 0..3 {
                    pix[k] += a * c[k];
                }
            }
        }
    }
}
fn jpeg(clouds: &[Cloud]) -> Option<Vec<u8>> {
    let mut canvas = Canvas(vec![[0.001, 0.002, 0.009]; SIZE * SIZE]);
    let mid = SIZE as f32 / 2.;
    canvas.glow(mid, mid, mid, [0.06, 0.18, 0.6], 0.07);
    for cloud in clouds {
        let [cx, cy, r] = cloud.center.map(|v| v * mid * 0.86);
        let scale = (r / (cloud.nodes.len() as f32).sqrt() * 0.15).clamp(1.7, 17.);
        let points: Vec<_> = cloud
            .nodes
            .iter()
            .map(|&[x, y, z, m]| {
                let c = if m < 0. {
                    [0.14, 0.16, 0.21]
                } else {
                    color(cloud.hue + 0.105 * z + 0.052 * x)
                };
                (
                    mid + cx + r * x,
                    mid + cy + r * y,
                    c,
                    scale * m * (1. + z * 0.28),
                )
            })
            .collect();
        for &(a, b, w) in &cloud.edges {
            let (x, y, c, _) = points[a];
            let (u, v, d, _) = points[b];
            let steps = ((x - u).hypot(y - v) * 1.3).ceil().max(1.) as usize;
            for i in 0..=steps {
                let t = i as f32 / steps as f32;
                let tint = std::array::from_fn(|k| c[k] * (1. - t) + d[k] * t);
                let bend = 0.18 * t * (1. - t);
                let px = x + (u - x) * t - (v - y) * bend;
                let py = y + (v - y) * t + (u - x) * bend;
                canvas.glow(px, py, 1.5 + w.sqrt() * 0.6, tint, 0.14 * w.sqrt());
                canvas.glow(px, py, 6., tint, 0.008 * w.sqrt());
            }
        }
        for (x, y, c, r) in points {
            if r < 0. {
                canvas.glow(x, y, -r * 1.6, c, 1.1);
                continue;
            }
            canvas.glow(x, y, r * 10., c, 0.056);
            canvas.glow(x, y, r * 4., c, 0.26);
            canvas.glow(x, y, r * 1.6, c, 2.4);
            canvas.glow(x, y, r * 0.88, [1.; 3], 2.2);
        }
    }
    let rgb: Vec<_> = canvas
        .0
        .into_iter()
        .flatten()
        .map(|v| ((1. - (-v).exp()).sqrt() * 255.) as u8)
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
