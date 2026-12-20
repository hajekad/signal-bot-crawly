//! CPU inference for one fixed sentence-transformers checkpoint. No hub client,
//! executable model files, prompt template, network service or training state.
use ndarray::{s, Array1, Array2, Axis};
use safetensors::{Dtype, SafeTensors};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, os::unix::fs::FileExt, path::Path};
use tokenizers::{models::ModelWrapper, Tokenizer};

const WIDTH: usize = 384;
const HEAD: usize = 32;
const WEIGHTS: &str = "eaa086f0ffee582aeb45b36e34cdd1fe2d6de2bef61f8a559a1bbc9bd955917b";
const VOCAB: &str = "2c3387be76557bd40970cec13153b3bbf80407865484b209e655e5e4729076b8";

fn verified(mut file: &File, size: usize, digest: &str) -> Option<Vec<u8>> {
    if file.metadata().ok()?.len() != size as u64 {
        return None;
    }
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).ok()?;
    let hash = Sha256::digest(&bytes);
    hash.iter()
        .zip(digest.as_bytes().as_chunks::<2>().0)
        .all(|(&actual, pair)| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                == Some(actual)
        })
        .then_some(bytes)
}

fn floats(bytes: &[u8]) -> impl Iterator<Item = f32> + '_ {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&x| f32::from_le_bytes(x))
}

type Matrix = Array2<f32>;
struct Affine(Matrix, Array1<f32>);
struct Norm(Array1<f32>, Array1<f32>);
struct Layer {
    q: Affine,
    k: Affine,
    v: Affine,
    out: Affine,
    norm: Norm,
    expand: Affine,
    project: Affine,
    final_norm: Norm,
}

impl Affine {
    fn apply(&self, x: &Matrix) -> Matrix {
        x.dot(&self.0.t()) + &self.1
    }
}

impl Norm {
    fn apply(&self, mut x: Matrix) -> Matrix {
        for mut row in x.rows_mut() {
            let mean = row.sum() / WIDTH as f32;
            row -= mean;
            let scale = (row.dot(&row) / WIDTH as f32 + 1e-12).sqrt().recip();
            row *= scale;
            row *= &self.0;
            row += &self.1;
        }
        x
    }
}

impl Layer {
    fn apply(&self, x: Matrix) -> Matrix {
        // One unpadded sentence. Attention never mixes sources or chats.
        let (q, k, v) = (self.q.apply(&x), self.k.apply(&x), self.v.apply(&x));
        let mut context = Matrix::zeros(x.dim());
        for i in (0..WIDTH).step_by(HEAD) {
            let head = s![.., i..i + HEAD];
            let mut a = q.slice(head).dot(&k.slice(head).t());
            for mut row in a.rows_mut() {
                let high = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                row.mapv_inplace(|v| ((v - high) / (HEAD as f32).sqrt()).exp());
                let sum = row.sum();
                row /= sum;
            }
            context.slice_mut(head).assign(&a.dot(&v.slice(head)));
        }
        let y = self.norm.apply(self.out.apply(&context) + x);
        let mut hidden = self.expand.apply(&y);
        // Tanh approximation of GELU.
        hidden
            .mapv_inplace(|v| 0.5 * v * (1. + (0.797_884_6 * v * (1. + 0.044_715 * v * v)).tanh()));
        self.final_norm.apply(self.project.apply(&hidden) + y)
    }
}

pub(super) struct Encoder {
    tokenizer: Tokenizer,
    // Keep the 384 MB vocabulary on the pinned, read-only file descriptor.
    // Only the transformer and position embeddings need to be resident.
    file: File,
    words: u64,
    position: Matrix,
    norm: Norm,
    layers: Vec<Layer>,
}

impl Encoder {
    pub fn load(dir: &Path) -> Option<Self> {
        let file = File::open(dir.join("model.safetensors")).ok()?;
        let data = verified(&file, 470_641_600, WEIGHTS)?;
        let (header, meta) = SafeTensors::read_metadata(&data).ok()?;
        let words = (8
            + header
            + meta
                .info("embeddings.word_embeddings.weight")?
                .data_offsets
                .0) as u64;
        let tensors = SafeTensors::deserialize(&data).ok()?;
        let get = |name: &str, shape: &[usize]| {
            let t = tensors.tensor(name).ok()?;
            (t.dtype() == Dtype::F32 && t.shape() == shape)
                .then(|| floats(t.data()).collect::<Vec<_>>())
        };
        let matrix = |name: &str, rows, cols| {
            Matrix::from_shape_vec((rows, cols), get(name, &[rows, cols])?).ok()
        };
        let affine = |name: &str, rows, cols| {
            Some(Affine(
                matrix(&format!("{name}.weight"), rows, cols)?,
                Array1::from(get(&format!("{name}.bias"), &[rows])?),
            ))
        };
        let norm = |name: &str| {
            Some(Norm(
                Array1::from(get(&format!("{name}.weight"), &[WIDTH])?),
                Array1::from(get(&format!("{name}.bias"), &[WIDTH])?),
            ))
        };
        let mut layers = Vec::new();
        for i in 0..12 {
            let prefix = format!("encoder.layer.{i}");
            let attention = |part| affine(&format!("{prefix}.attention.{part}"), WIDTH, WIDTH);
            layers.push(Layer {
                q: attention("self.query")?,
                k: attention("self.key")?,
                v: attention("self.value")?,
                out: attention("output.dense")?,
                norm: norm(&format!("{prefix}.attention.output.LayerNorm"))?,
                expand: affine(&format!("{prefix}.intermediate.dense"), 1536, WIDTH)?,
                project: affine(&format!("{prefix}.output.dense"), WIDTH, 1536)?,
                final_norm: norm(&format!("{prefix}.output.LayerNorm"))?,
            });
        }
        let norm = norm("embeddings.LayerNorm")?;
        let position = matrix("embeddings.position_embeddings.weight", 512, WIDTH)?
            + matrix("embeddings.token_type_embeddings.weight", 2, WIDTH)?.row(0);
        drop(data);

        let vocab = File::open(dir.join("tokenizer.json")).ok()?;
        let mut tokenizer = Tokenizer::from_bytes(verified(&vocab, 9_081_518, VOCAB)?).ok()?;
        let ModelWrapper::Unigram(mut model) = tokenizer.get_model().clone() else {
            return None;
        };
        // Default Unigram caches literal input across calls. No shared text.
        model.resize_cache(0);
        tokenizer.with_model(model);
        tokenizer.with_padding(None);
        Some(Self {
            tokenizer,
            file,
            words,
            position,
            norm,
            layers,
        })
    }

    pub fn embed(&self, text: &str) -> Option<Array1<f32>> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(4096);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let text = &text[..end];
        let tokens = self.tokenizer.encode_fast(text, true).ok()?;
        let ids = tokens.get_ids();
        if !(3..=128).contains(&ids.len()) {
            return None;
        }
        let mut x = self.position.slice(s![..ids.len(), ..]).to_owned();
        let mut buf = [0; WIDTH * 4];
        for (mut row, &id) in x.rows_mut().into_iter().zip(ids) {
            let offset = self.words + u64::from(id) * buf.len() as u64;
            self.file.read_exact_at(&mut buf, offset).ok()?;
            for (p, value) in row.iter_mut().zip(floats(&buf)) {
                *p += value;
            }
        }
        x = self.norm.apply(x);
        for layer in &self.layers {
            x = layer.apply(x);
        }
        // L2 normalization cancels the divisor in mean pooling.
        let mut pooled = x.sum_axis(Axis(0));
        let length = pooled.dot(&pooled).sqrt();
        if !length.is_finite() || length <= 0. {
            return None;
        }
        pooled /= length;
        Some(pooled)
    }
}
