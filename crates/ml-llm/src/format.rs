//! `.pslm` 64-byte-aligned binary container format for quantized pg-plansight
//! language models.
//!
//! Layout (all multi-byte integers are little-endian):
//! - `[0..128]`: 128-byte header (`PSLM\0\0\0\x01`, version, tensor count,
//!   `xxh3_64` payload checksum, and [`ModelConfig`]).
//! - `[128..128 + n_tensors * 64]`: tensor directory entries (64 bytes each).
//! - Tensor payload region: starts at the 64-byte boundary after the directory;
//!   each tensor is placed at a 64-byte-aligned offset relative to the payload
//!   region start.
//!
//! Memory is managed via [`AlignedBuf`] backed by `std::alloc::Layout` with
//! 64-byte alignment (no `mmap` UB).

use hashbrown::HashMap;
use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::fmt;
use std::ptr::NonNull;
use xxhash_rust::xxh3::Xxh3;

/// 8-byte file magic: `PSLM\0\0\0\x01`.
pub const PSLM_MAGIC: [u8; 8] = *b"PSLM\0\0\0\x01";

/// Container format version stored in the header.
pub const PSLM_VERSION: u32 = 1;

/// Fixed 64-byte alignment for container buffers and tensor payloads.
pub const PSLM_ALIGNMENT: usize = 64;

/// Fixed header size in bytes (2 cache lines = 128 bytes).
pub const PSLM_HEADER_SIZE: usize = 128;

/// Fixed tensor directory entry size in bytes (1 cache line = 64 bytes).
pub const PSLM_ENTRY_SIZE: usize = 64;

/// Maximum UTF-8 byte length of a tensor name in the directory.
pub const PSLM_MAX_NAME_LEN: usize = 32;

/// Tensor data type stored in a `.pslm` container.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TensorDType {
    F32 = 0,
    Q4_0 = 1,
    Q8_0 = 2,
}

impl TensorDType {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::F32),
            1 => Some(Self::Q4_0),
            2 => Some(Self::Q8_0),
            _ => None,
        }
    }
}

/// Architecture hyperparameters for the GQA decoder model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelConfig {
    pub vocab_size: u32,
    pub dim: u32,
    pub hidden_dim: u32,
    pub n_layers: u32,
    pub n_heads: u32,
    pub n_kv_heads: u32,
    pub max_seq_len: u32,
    pub rope_theta_bits: u32,
    pub rms_norm_eps_bits: u32,
    pub bos_token_id: u32,
    pub eos_token_id: u32,
}

impl ModelConfig {
    /// Target 52.5M parameter configuration (`d=512, d_ff=1536, 16 layers, GQA 8/4`).
    pub fn config_52m() -> Self {
        Self {
            vocab_size: 8192,
            dim: 512,
            hidden_dim: 1536,
            n_layers: 16,
            n_heads: 8,
            n_kv_heads: 4,
            max_seq_len: 1024,
            rope_theta_bits: 10_000.0f32.to_bits(),
            rms_norm_eps_bits: 1e-5f32.to_bits(),
            bos_token_id: 1,
            eos_token_id: 2,
        }
    }

    /// Dimension per attention head (`dim / n_heads`).
    #[inline]
    pub fn head_dim(&self) -> usize {
        (self.dim / self.n_heads) as usize
    }

    /// Total key/value projection dimension (`n_kv_heads * head_dim`).
    #[inline]
    pub fn kv_dim(&self) -> usize {
        (self.n_kv_heads as usize) * self.head_dim()
    }

    /// RoPE base frequency (`theta`).
    #[inline]
    pub fn rope_theta(&self) -> f32 {
        f32::from_bits(self.rope_theta_bits)
    }

    /// RMSNorm epsilon.
    #[inline]
    pub fn rms_norm_eps(&self) -> f32 {
        f32::from_bits(self.rms_norm_eps_bits)
    }

    /// Validate structural invariants required by the quantized GQA forward pass.
    pub fn validate(&self) -> Result<(), FormatError> {
        if self.vocab_size == 0 || self.n_layers == 0 || self.max_seq_len == 0 {
            return Err(FormatError::InvalidConfig(
                "vocab_size, n_layers, and max_seq_len must be non-zero",
            ));
        }
        if self.dim == 0 || !self.dim.is_multiple_of(32) {
            return Err(FormatError::InvalidConfig(
                "dim must be a positive multiple of 32",
            ));
        }
        if self.hidden_dim == 0 || !self.hidden_dim.is_multiple_of(32) {
            return Err(FormatError::InvalidConfig(
                "hidden_dim must be a positive multiple of 32",
            ));
        }
        if self.n_heads == 0 || self.n_kv_heads == 0 {
            return Err(FormatError::InvalidConfig(
                "n_heads and n_kv_heads must be non-zero",
            ));
        }
        if !self.n_heads.is_multiple_of(self.n_kv_heads) {
            return Err(FormatError::InvalidConfig(
                "n_heads must be divisible by n_kv_heads",
            ));
        }
        if !self.dim.is_multiple_of(self.n_heads) {
            return Err(FormatError::InvalidConfig(
                "dim must be divisible by n_heads",
            ));
        }
        let head_dim = self.dim / self.n_heads;
        if !head_dim.is_multiple_of(2) {
            return Err(FormatError::InvalidConfig("head_dim must be even for RoPE"));
        }
        let kv_dim = (self.n_kv_heads as usize)
            .checked_mul(head_dim as usize)
            .ok_or(FormatError::InvalidConfig("kv_dim overflows usize"))?;
        if kv_dim == 0 || u32::try_from(kv_dim).is_err() {
            return Err(FormatError::InvalidConfig("kv_dim out of range"));
        }
        let dim_usize = self.dim as usize;
        let hidden_usize = self.hidden_dim as usize;
        let vocab_usize = self.vocab_size as usize;
        let n_layers_usize = self.n_layers as usize;
        let max_seq_usize = self.max_seq_len as usize;
        let _ = n_layers_usize
            .checked_mul(max_seq_usize)
            .and_then(|v| v.checked_mul(kv_dim))
            .ok_or(FormatError::InvalidConfig("KV cache size overflows usize"))?;
        let _ = vocab_usize
            .checked_mul(dim_usize)
            .ok_or(FormatError::InvalidConfig("embedding size overflows usize"))?;
        let _ = hidden_usize
            .checked_mul(dim_usize)
            .ok_or(FormatError::InvalidConfig(
                "FFN weight size overflows usize",
            ))?;
        let eps = self.rms_norm_eps();
        if !eps.is_finite() || eps <= 0.0 {
            return Err(FormatError::InvalidConfig(
                "rms_norm_eps must be finite and positive",
            ));
        }
        let theta = self.rope_theta();
        if !theta.is_finite() || theta <= 0.0 {
            return Err(FormatError::InvalidConfig(
                "rope_theta must be finite and positive",
            ));
        }
        Ok(())
    }
}

/// Errors returned while encoding or decoding a `.pslm` container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    TooShort,
    BadMagic,
    UnsupportedVersion(u32),
    ChecksumMismatch {
        expected: u64,
        actual: u64,
    },
    InvalidConfig(&'static str),
    InvalidDType(u32),
    InvalidTensorName,
    NameTooLong(String),
    DuplicateTensor(String),
    MissingTensor(String),
    TensorOutOfBounds(String),
    UnalignedTensor(String),
    TensorSizeMismatch {
        name: String,
        expected: usize,
        actual: usize,
    },
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "PSLM buffer is truncated"),
            Self::BadMagic => write!(f, "invalid PSLM magic bytes"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported PSLM version {v}"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "PSLM xxh3_64 checksum mismatch: expected {expected:#018x}, got {actual:#018x}"
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid ModelConfig: {msg}"),
            Self::InvalidDType(v) => write!(f, "unknown tensor dtype tag {v}"),
            Self::InvalidTensorName => write!(f, "tensor name is not valid UTF-8"),
            Self::NameTooLong(name) => {
                write!(f, "tensor name exceeds {PSLM_MAX_NAME_LEN} bytes: {name}")
            }
            Self::DuplicateTensor(name) => write!(f, "duplicate tensor entry: {name}"),
            Self::MissingTensor(name) => write!(f, "missing required tensor: {name}"),
            Self::TensorOutOfBounds(name) => write!(f, "tensor payload out of bounds: {name}"),
            Self::UnalignedTensor(name) => {
                write!(f, "tensor payload is not 64-byte aligned: {name}")
            }
            Self::TensorSizeMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "tensor '{name}' byte size mismatch: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for FormatError {}

/// 64-byte-aligned owned byte buffer allocated via `std::alloc::Layout`.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
    layout: Layout,
}

// SAFETY: `AlignedBuf` owns its heap allocation exclusively and exposes no
// interior mutability, matching `Vec<u8>`.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    /// Allocate a zero-initialized buffer of `len` bytes with 64-byte alignment.
    pub fn zeroed(len: usize) -> Self {
        if len == 0 {
            return Self {
                ptr: NonNull::new(std::ptr::without_provenance_mut(PSLM_ALIGNMENT))
                    .expect("PSLM_ALIGNMENT is non-zero"),
                len: 0,
                layout: Layout::from_size_align(0, PSLM_ALIGNMENT).expect("valid empty layout"),
            };
        }
        let layout = Layout::from_size_align(len, PSLM_ALIGNMENT)
            .expect("AlignedBuf size exceeds isize::MAX");
        // SAFETY: `layout.size() > 0` and alignment is a power of two (64).
        let raw = unsafe { alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(raw) else {
            handle_alloc_error(layout);
        };
        Self { ptr, len, layout }
    }

    /// Copy `bytes` into a freshly allocated 64-byte-aligned buffer.
    pub fn from_slice(bytes: &[u8]) -> Self {
        let mut buf = Self::zeroed(bytes.len());
        buf.as_mut_slice().copy_from_slice(bytes);
        buf
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `ptr` is valid for `len` initialized bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: `ptr` is uniquely owned and valid for `len` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: `ptr` was allocated by `alloc_zeroed` with `self.layout`.
            unsafe {
                dealloc(self.ptr.as_ptr(), self.layout);
            }
        }
    }
}

impl fmt::Debug for AlignedBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlignedBuf")
            .field("len", &self.len)
            .field(
                "aligned_64",
                &(self.ptr.as_ptr() as usize).is_multiple_of(PSLM_ALIGNMENT),
            )
            .finish()
    }
}

/// Specification of a tensor to write into a `.pslm` container.
pub struct TensorSpec<'a> {
    pub name: &'a str,
    pub dtype: TensorDType,
    pub dims: [u32; 2],
    pub data: &'a [u8],
}

/// Parsed tensor directory entry inside a decoded [`PslmFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TensorEntry {
    pub name: String,
    pub dtype: TensorDType,
    pub dims: [u32; 2],
    pub offset: usize,
    pub byte_len: usize,
}

/// Decoded, checksum-verified `.pslm` container resident in a 64-byte-aligned buffer.
#[derive(Debug)]
pub struct PslmFile {
    pub config: ModelConfig,
    pub checksum: u64,
    data_start: usize,
    entries: Vec<TensorEntry>,
    index: HashMap<String, usize>,
    buf: AlignedBuf,
}

impl PslmFile {
    /// Look up a tensor directory entry by name.
    pub fn tensor_entry(&self, name: &str) -> Option<&TensorEntry> {
        self.index.get(name).map(|&idx| &self.entries[idx])
    }

    /// Return the raw 64-byte-aligned payload slice for a tensor.
    pub fn tensor_bytes(&self, name: &str) -> Result<(&TensorEntry, &[u8]), FormatError> {
        let entry = self
            .tensor_entry(name)
            .ok_or_else(|| FormatError::MissingTensor(name.to_string()))?;
        let start = self.data_start + entry.offset;
        let end = start + entry.byte_len;
        Ok((entry, &self.buf.as_slice()[start..end]))
    }

    /// List all tensor entries in container order.
    pub fn entries(&self) -> &[TensorEntry] {
        &self.entries
    }

    /// Underlying 64-byte-aligned container bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

#[inline]
fn checked_align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

/// Compute `xxh3_64` over the header prefix (`[0..16]`, covering magic, version,
/// and `n_tensors`) plus the config/directory/payload region (`[24..]`),
/// excluding only the 8-byte checksum slot `[16..24]`.
fn compute_pslm_checksum(bytes: &[u8]) -> u64 {
    let mut hasher = Xxh3::new();
    hasher.update(&bytes[0..16]);
    hasher.update(&bytes[24..]);
    hasher.digest()
}

fn write_u32_le(dst: &mut [u8], offset: usize, val: u32) {
    dst[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(dst: &mut [u8], offset: usize, val: u64) {
    dst[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

fn read_u32_le(src: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        src[offset],
        src[offset + 1],
        src[offset + 2],
        src[offset + 3],
    ])
}

fn read_u64_le(src: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        src[offset],
        src[offset + 1],
        src[offset + 2],
        src[offset + 3],
        src[offset + 4],
        src[offset + 5],
        src[offset + 6],
        src[offset + 7],
    ])
}

/// Encode a [`ModelConfig`] and tensor list into a 64-byte-aligned `.pslm`
/// container with an `xxh3_64` integrity checksum.
pub fn encode_pslm(
    config: &ModelConfig,
    tensors: &[TensorSpec<'_>],
) -> Result<AlignedBuf, FormatError> {
    config.validate()?;

    let n_tensors = u32::try_from(tensors.len())
        .map_err(|_| FormatError::InvalidConfig("tensor count exceeds u32::MAX"))?;

    let mut seen = HashMap::with_capacity(tensors.len());
    let mut rel_offsets = Vec::with_capacity(tensors.len());
    let mut cursor = 0usize;

    for spec in tensors {
        if spec.name.is_empty() || spec.name.len() > PSLM_MAX_NAME_LEN {
            return Err(FormatError::NameTooLong(spec.name.to_string()));
        }
        if seen.insert(spec.name, ()).is_some() {
            return Err(FormatError::DuplicateTensor(spec.name.to_string()));
        }
        let aligned = checked_align_up(cursor, PSLM_ALIGNMENT)
            .ok_or(FormatError::InvalidConfig("PSLM payload offset overflow"))?;
        rel_offsets.push(aligned);
        cursor = aligned
            .checked_add(spec.data.len())
            .ok_or(FormatError::InvalidConfig("PSLM payload size overflow"))?;
    }

    let dir_size = tensors
        .len()
        .checked_mul(PSLM_ENTRY_SIZE)
        .ok_or(FormatError::InvalidConfig("PSLM directory size overflow"))?;
    let dir_end = PSLM_HEADER_SIZE
        .checked_add(dir_size)
        .ok_or(FormatError::InvalidConfig("PSLM directory end overflow"))?;
    let data_start = checked_align_up(dir_end, PSLM_ALIGNMENT)
        .ok_or(FormatError::InvalidConfig("PSLM data_start overflow"))?;
    let total_size = data_start
        .checked_add(cursor)
        .and_then(|v| checked_align_up(v, PSLM_ALIGNMENT))
        .ok_or(FormatError::InvalidConfig("PSLM total size overflow"))?;

    let mut buf = AlignedBuf::zeroed(total_size);
    let out = buf.as_mut_slice();

    // Write tensor directory entries.
    for (i, spec) in tensors.iter().enumerate() {
        let base = PSLM_HEADER_SIZE + i * PSLM_ENTRY_SIZE;
        let name_bytes = spec.name.as_bytes();
        out[base..base + name_bytes.len()].copy_from_slice(name_bytes);
        write_u32_le(out, base + 32, spec.dtype as u32);
        write_u32_le(out, base + 36, 2); // n_dims
        write_u32_le(out, base + 40, spec.dims[0]);
        write_u32_le(out, base + 44, spec.dims[1]);
        write_u64_le(out, base + 48, rel_offsets[i] as u64);
        write_u64_le(out, base + 56, spec.data.len() as u64);

        let payload_pos = data_start + rel_offsets[i];
        out[payload_pos..payload_pos + spec.data.len()].copy_from_slice(spec.data);
    }

    // Write header fields (except checksum first).
    out[0..8].copy_from_slice(&PSLM_MAGIC);
    write_u32_le(out, 8, PSLM_VERSION);
    write_u32_le(out, 12, n_tensors);
    // [16..24] reserved for checksum (computed over [0..16] + [24..total_size]).
    write_u32_le(out, 24, config.vocab_size);
    write_u32_le(out, 28, config.dim);
    write_u32_le(out, 32, config.hidden_dim);
    write_u32_le(out, 36, config.n_layers);
    write_u32_le(out, 40, config.n_heads);
    write_u32_le(out, 44, config.n_kv_heads);
    write_u32_le(out, 48, config.max_seq_len);
    write_u32_le(out, 52, config.rope_theta_bits);
    write_u32_le(out, 56, config.rms_norm_eps_bits);
    write_u32_le(out, 60, config.bos_token_id);
    write_u32_le(out, 64, config.eos_token_id);

    let checksum = compute_pslm_checksum(out);
    write_u64_le(out, 16, checksum);

    Ok(buf)
}

/// Decode and validate a `.pslm` binary container into a 64-byte-aligned [`PslmFile`].
pub fn decode_pslm(bytes: &[u8]) -> Result<PslmFile, FormatError> {
    if bytes.len() < PSLM_HEADER_SIZE {
        return Err(FormatError::TooShort);
    }
    if bytes[0..8] != PSLM_MAGIC {
        return Err(FormatError::BadMagic);
    }
    let version = read_u32_le(bytes, 8);
    if version != PSLM_VERSION {
        return Err(FormatError::UnsupportedVersion(version));
    }

    let n_tensors = read_u32_le(bytes, 12) as usize;
    let expected_checksum = read_u64_le(bytes, 16);
    let actual_checksum = compute_pslm_checksum(bytes);
    if expected_checksum != actual_checksum {
        return Err(FormatError::ChecksumMismatch {
            expected: expected_checksum,
            actual: actual_checksum,
        });
    }

    let config = ModelConfig {
        vocab_size: read_u32_le(bytes, 24),
        dim: read_u32_le(bytes, 28),
        hidden_dim: read_u32_le(bytes, 32),
        n_layers: read_u32_le(bytes, 36),
        n_heads: read_u32_le(bytes, 40),
        n_kv_heads: read_u32_le(bytes, 44),
        max_seq_len: read_u32_le(bytes, 48),
        rope_theta_bits: read_u32_le(bytes, 52),
        rms_norm_eps_bits: read_u32_le(bytes, 56),
        bos_token_id: read_u32_le(bytes, 60),
        eos_token_id: read_u32_le(bytes, 64),
    };
    config.validate()?;

    let dir_bytes = n_tensors
        .checked_mul(PSLM_ENTRY_SIZE)
        .ok_or(FormatError::TooShort)?;
    let dir_end = PSLM_HEADER_SIZE
        .checked_add(dir_bytes)
        .ok_or(FormatError::TooShort)?;
    let data_start = checked_align_up(dir_end, PSLM_ALIGNMENT).ok_or(FormatError::TooShort)?;
    if bytes.len() < data_start {
        return Err(FormatError::TooShort);
    }

    let mut entries = Vec::with_capacity(n_tensors);
    let mut index = HashMap::with_capacity(n_tensors);

    for i in 0..n_tensors {
        let base = PSLM_HEADER_SIZE + i * PSLM_ENTRY_SIZE;
        let raw_name = &bytes[base..base + PSLM_MAX_NAME_LEN];
        let name_len = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(PSLM_MAX_NAME_LEN);
        let name = std::str::from_utf8(&raw_name[..name_len])
            .map_err(|_| FormatError::InvalidTensorName)?
            .to_string();
        if name.is_empty() {
            return Err(FormatError::InvalidTensorName);
        }

        let dtype_raw = read_u32_le(bytes, base + 32);
        let dtype = TensorDType::from_u32(dtype_raw).ok_or(FormatError::InvalidDType(dtype_raw))?;
        let dims = [read_u32_le(bytes, base + 40), read_u32_le(bytes, base + 44)];
        let offset = usize::try_from(read_u64_le(bytes, base + 48))
            .map_err(|_| FormatError::TensorOutOfBounds(name.clone()))?;
        let byte_len = usize::try_from(read_u64_le(bytes, base + 56))
            .map_err(|_| FormatError::TensorOutOfBounds(name.clone()))?;

        if !offset.is_multiple_of(PSLM_ALIGNMENT) {
            return Err(FormatError::UnalignedTensor(name));
        }
        let abs_start = data_start
            .checked_add(offset)
            .ok_or_else(|| FormatError::TensorOutOfBounds(name.clone()))?;
        let abs_end = abs_start
            .checked_add(byte_len)
            .ok_or_else(|| FormatError::TensorOutOfBounds(name.clone()))?;
        if abs_end > bytes.len() {
            return Err(FormatError::TensorOutOfBounds(name));
        }

        if index.insert(name.clone(), i).is_some() {
            return Err(FormatError::DuplicateTensor(name));
        }
        entries.push(TensorEntry {
            name,
            dtype,
            dims,
            offset,
            byte_len,
        });
    }

    let buf = AlignedBuf::from_slice(bytes);
    Ok(PslmFile {
        config,
        checksum: expected_checksum,
        data_start,
        entries,
        index,
        buf,
    })
}
