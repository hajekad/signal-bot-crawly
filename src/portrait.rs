//! Text-free projection of the memory engine's shared coordinates.
use crate::{
    audio,
    graph::space::{distance, Frame, Point, Space},
    rpc,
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
#[derive(Serialize)]
struct Cloud {
    hue: f32,
    total: usize,
    structural: Vec<Point>,
    nodes: Vec<[f32; 4]>,
    edges: Vec<Edge>,
}

pub struct Publisher {
    tx: SyncSender<()>,
    latest: Arc<Mutex<Option<Arc<Frame>>>>,
    sent: Option<u64>,
}
impl Publisher {
    pub fn start(endpoint: rpc::Endpoint) -> Option<Self> {
        let dir = directory()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(None::<Arc<Frame>>));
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
                        let Some(frame) = inbox.lock().unwrap().take() else {
                            continue;
                        };
                        let stamp = frame.stamp;
                        retry = None;
                        if !stamp.current() {
                            continue;
                        }
                        let clouds = project(&frame);
                        if !stamp.current() {
                            continue;
                        }
                        let html = include_str!("portrait.html")
                            .replace("__CLOUDS__", &serde_json::to_string(&clouds).unwrap());
                        let Some(image) = jpeg(&clouds) else {
                            eprintln!("Memory portrait encoder failed");
                            stamp.retire();
                            continue;
                        };
                        if !stamp.current() {
                            continue;
                        }
                        retry = Some((stamp, html, image));
                        backoff = 5;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return,
                }
                let Some((stamp, html, image)) = &retry else {
                    continue;
                };
                if !stamp.publishable() {
                    retry = None;
                    continue;
                }
                match save(&dir, html.as_bytes(), image, || stamp.publishable()) {
                    Ok(true) => {}
                    Ok(false) => {
                        retry = None;
                        continue;
                    }
                    Err(_) => {
                        eprintln!("Cannot write private memory portrait; retrying");
                        backoff = (backoff * 2).min(300);
                        continue;
                    }
                }
                // Separate, unsubscribed connection: an avatar upload must not
                // take the chat RPC lock or delay typing and incoming calls.
                let data = format!(
                    "data:image/jpeg;filename=graph.jpg;base64,{}",
                    STANDARD.encode(image)
                );
                let params = serde_json::json!({"avatar":data});
                let result = match rpc::Rpc::connect(&endpoint, Duration::from_secs(2)) {
                    Ok(mut rpc) => rpc.call_when("updateProfile", params, |_| stamp.publishable()),
                    Err(e) => Err(e),
                };
                if result.is_ok() {
                    println!("Memory portrait updated");
                    retry = None;
                    backoff = 5;
                } else if !stamp.current() {
                    retry = None;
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
    pub fn refresh(&mut self, space: &Space) {
        let Some(frame) = space.current() else { return };
        if self.sent == Some(frame.stamp.edition) {
            return;
        }
        self.sent = Some(frame.stamp.edition);
        *self.latest.lock().unwrap() = Some(frame);
        let _ = self.tx.try_send(());
    }
}

fn save(
    dir: &Path,
    html: &[u8],
    image: &[u8],
    mut current: impl FnMut() -> bool,
) -> std::io::Result<bool> {
    let files = [("memory.html", html), ("avatar.jpg", image)]
        .map(|(name, bytes)| (dir.join(format!(".{name}.tmp")), dir.join(name), bytes));
    let result = (|| {
        for (tmp, _, bytes) in &files {
            fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(tmp)?
                .write_all(bytes)?;
        }
        for (tmp, dest, _) in &files {
            if !current() {
                return Ok(false);
            }
            fs::rename(tmp, dest)?;
        }
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        for (tmp, _, _) in files {
            let _ = fs::remove_file(tmp);
        }
    }
    result
}

// One conversion of world units to camera units for the entire archive.
fn project(frame: &Frame) -> Vec<Cloud> {
    let extent = frame
        .positions
        .iter()
        .chain(&frame.structural)
        .map(|p| distance(*p, [0.; 3]))
        .fold(0.01f32, f32::max);
    let mut base = 0;
    let mut clouds = Vec::new();
    for layer in &frame.layers {
        let hue = (layer.token as u32 as f64 / (u32::MAX as f64 + 1.)) as f32;
        let n = layer.topology.seeds.len();
        let total = n + layer.dormant;
        let mut mass = vec![0f32; n];
        let edges = layer
            .topology
            .edges
            .iter()
            .map(|e| {
                mass[e.a] += e.weight as f32;
                mass[e.b] += e.weight as f32;
                (e.a, e.b, e.weight as f32)
            })
            .collect();
        let mut nodes = Vec::with_capacity(total);
        let mut structural = Vec::with_capacity(total);
        for (i, m) in mass.into_iter().enumerate() {
            let [x, y, z] = frame.positions[base + i].map(|v| v / extent);
            nodes.push([x, y, z, 1. + m.ln_1p() * 0.43]);
            structural.push(frame.structural[base + i].map(|v| v / extent));
        }
        base += n;
        // Hidden records contribute only a count, never their old positions.
        for i in 0..layer.dormant {
            let a = 2.399_963 * i as f32 + TAU * hue;
            let r = ((i as f32 + 0.5) / layer.dormant as f32).sqrt();
            let (x, y) = (r * a.cos(), r * a.sin());
            nodes.push([x, y, -0.5, -1.]);
            structural.push([x, y, -0.5]);
        }
        clouds.push(Cloud {
            hue,
            total,
            structural,
            nodes,
            edges,
        });
    }
    clouds.sort_by_key(|c| std::cmp::Reverse(c.total));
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
    let r = mid * 0.9;
    let count = clouds.iter().map(|c| c.total).sum::<usize>().max(1);
    let scale = (r / (count as f32).sqrt() * 0.13).clamp(1.7, 17.);
    for (layer, cloud) in clouds.iter().enumerate() {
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
                    mid + r * (c * x + s * z) * q,
                    mid + r * (y * u - b * v) * q,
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
    use super::*;
    use crate::{
        channel::{Message, Quote},
        graph::{space, Archive, Topology},
        retention::{self, Change},
    };

    fn from_archive(archive: &Archive) -> Vec<Cloud> {
        project(&space::fixture(space::snapshot(archive, "secret")))
    }

    #[test]
    fn every_message_and_chat_survives_the_old_display_limits() {
        let layers = (0..97)
            .map(|i| space::Layer {
                token: i,
                dormant: if i == 0 { 8192 } else { 0 },
                topology: Topology {
                    seeds: vec![i.wrapping_mul(0x9e3779b97f4a7c15)],
                    edges: vec![],
                    affinities: vec![],
                    cohesion: 0.,
                },
            })
            .collect();
        let clouds = project(&space::fixture(layers));
        assert_eq!(clouds.len(), 97);
        assert_eq!(clouds.iter().map(|c| c.nodes.len()).sum::<usize>(), 8289);
    }

    #[test]
    fn withdrawal_after_staging_stops_each_remaining_rename() {
        let dir = std::env::temp_dir().join(format!(
            "portrait-{}-{}",
            std::process::id(),
            retention::now()
        ));
        fs::create_dir(&dir).unwrap();
        for allowed in 0..=2 {
            fs::write(dir.join("memory.html"), b"old").unwrap();
            fs::write(dir.join("avatar.jpg"), b"old").unwrap();
            let mut checks = 0;
            let published = save(&dir, b"html", b"jpeg", || {
                if checks == 0 {
                    assert_eq!(fs::read(dir.join(".memory.html.tmp")).unwrap(), b"html");
                    assert_eq!(fs::read(dir.join(".avatar.jpg.tmp")).unwrap(), b"jpeg");
                }
                checks += 1;
                checks <= allowed
            })
            .unwrap();
            assert_eq!(published, allowed == 2);
            assert_eq!(
                fs::read_to_string(dir.join("memory.html")).unwrap(),
                if allowed > 0 { "html" } else { "old" }
            );
            assert_eq!(
                fs::read_to_string(dir.join("avatar.jpg")).unwrap(),
                if allowed > 1 { "jpeg" } else { "old" }
            );
            assert!(!dir.join(".memory.html.tmp").exists());
            assert!(!dir.join(".avatar.jpg.tmp").exists());
        }
        fs::remove_dir_all(dir).unwrap();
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
                        vec![crate::channel::Mention {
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
            group_id: Some(chat.into()),
            sender: quote.author.clone(),
            timestamp,
            text: quote.text.clone(),
            ..Default::default()
        };
        archive.insert(chat, message(1));
        archive.insert(chat, message(2));
        archive.forget(chat);
        let grey = from_archive(&archive);
        assert_eq!(grey[0].nodes.len(), 2);
        assert!(grey[0].nodes.iter().all(|n| n[3] < 0.));
        archive.insert(
            chat,
            Message {
                quote: Some(quote.clone()),
                ..message(3)
            },
        );
        archive.insert(
            "second",
            Message {
                group_id: Some("second".into()),
                ..message(4)
            },
        );
        let clouds = from_archive(&archive);
        assert_eq!(clouds[0].hue, grey[0].hue);
        assert_ne!(clouds[0].hue, clouds[1].hue);
        assert_eq!(clouds[0].nodes.iter().filter(|n| n[3] < 0.).count(), 1);
        assert_eq!(clouds[0].edges.len(), 1);
        let payload = serde_json::to_string(&clouds).unwrap();
        assert_eq!(
            payload,
            serde_json::to_string(&from_archive(&archive)).unwrap()
        );
        for private in [chat, "secret", &quote.author, &quote.text] {
            assert!(!payload.contains(private));
        }
        archive.change(chat, Change::Delete(quote));
        let after = from_archive(&archive);
        assert_eq!(after[0].nodes.len(), 2);
        assert!(after[0].edges.is_empty());
    }
}
