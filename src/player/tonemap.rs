//! Tone mapping of HDR frames (PQ or HLG, usually BT.2020) to SDR BT.709.
//!
//! Without this step an HDR frame reaches the renderer with its PQ codes
//! interpreted as an SDR gamma curve, which shows reference white as mid grey
//! and drains the colours. The mapper follows what broadcast and desktop
//! players do: decode the transfer function to absolute luminance, keep
//! everything up to the 203 nit reference white of BT.2408 as is, compress the
//! highlights above it with the BT.2390 EETF, convert the gamut to BT.709 in
//! linear light and encode with BT.1886.
//!
//! All non-linear functions live in lookup tables built once per stream, so
//! the per-pixel work is a few matrix multiplications. Frames are processed in
//! 2×2 blocks sharing one chroma sample and in row bands on several threads.

use std::thread;

/// Reference white of HDR productions that maps to SDR white (BT.2408).
pub const REFERENCE_WHITE: f32 = 203.0;
/// Peak assumed when a stream carries no light-level metadata.
pub const DEFAULT_PEAK: f32 = 1000.0;
/// Highest source peak the static curve is built for. Brighter masters would
/// push reference white far below SDR white; clipping their rare speculars
/// is the lesser evil without per-scene peak detection.
pub const MAX_PEAK: f32 = 1000.0;
const HLG_PEAK: f32 = 1000.0;
const TABLE: usize = 4096;
const SCALE: f32 = (TABLE - 1) as f32;
const MAX_THREADS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transfer {
  Pq,
  Hlg,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
  Bt2020,
  Bt709,
}

/// Everything that decides how a stream's samples turn into SDR samples.
/// Two frames with equal parameters share one mapper.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Parameters {
  pub transfer: Transfer,
  pub matrix: Matrix,
  /// Chromaticities of the source; BT.2020 needs a gamut conversion.
  pub wide_gamut: bool,
  pub full_range: bool,
  pub bits: u32,
  /// Peak luminance of the source in nits.
  pub peak: f32,
}

/// Three 16-bit planes of a 4:2:0 frame with their row pitches in samples.
pub struct Source<'a> {
  pub y: &'a [u16],
  pub u: &'a [u16],
  pub v: &'a [u16],
  pub y_pitch: usize,
  pub uv_pitch: usize,
}

pub struct ToneMapper {
  parameters: Parameters,
  /// Code value, scaled to `0..=1`, to luminance in nits (PQ) or to scene
  /// light `0..=1` (HLG).
  decode: Table,
  /// HLG only: indexed by sqrt(scene luminance), the OOTF gain to nits.
  ootf: Table,
  /// Indexed by sqrt(nits / peak): the BT.1886-encoded SDR value of a
  /// channel after the BT.2390 compression. One lookup replaces the
  /// compression, the normalisation and the encoding. Applied per channel,
  /// which keeps saturated highlights coloured instead of fading them.
  output: Table,
  /// Indexed by the luma code: the encoded SDR value of a neutral sample,
  /// the whole pipeline for grey. Pixels take their luma from this curve
  /// relative to their block, see `block_row`.
  grey: Table,
  inverse_peak: f32,
  luma_offset: f32,
  luma_scale: f32,
  chroma_offset: f32,
  chroma_scale: f32,
  /// Cr→R, Cb→G, Cr→G, Cb→B of the source matrix.
  coefficients: [f32; 4],
}

/// A lookup table whose fixed size lets `lookup` index without bounds checks.
type Table = Box<[f32; TABLE]>;

fn table(f: impl Fn(f32) -> f32) -> Table {
  let values = (0..TABLE).map(|i| f(i as f32 / SCALE)).collect::<Vec<_>>();
  values.into_boxed_slice().try_into().unwrap()
}

#[inline(always)]
fn lookup(table: &Table, value: f32) -> f32 {
  // NaN clamps to 0 and the mask keeps any rounding inside the table.
  table[(value.clamp(0.0, 1.0) * SCALE) as usize & (TABLE - 1)]
}

fn pq_eotf(code: f32) -> f32 {
  const M1: f32 = 0.159_301_76;
  const M2: f32 = 78.84375;
  const C1: f32 = 0.8359375;
  const C2: f32 = 18.8515625;
  const C3: f32 = 18.6875;
  let p = code.clamp(0.0, 1.0).powf(1.0 / M2);
  10_000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

fn pq_oetf(nits: f32) -> f32 {
  const M1: f32 = 0.159_301_76;
  const M2: f32 = 78.84375;
  const C1: f32 = 0.8359375;
  const C2: f32 = 18.8515625;
  const C3: f32 = 18.6875;
  let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
  ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

fn hlg_inverse_oetf(code: f32) -> f32 {
  const A: f32 = 0.178_832_77;
  const B: f32 = 0.284_668_92;
  const C: f32 = 0.559_910_73;
  let code = code.clamp(0.0, 1.0);
  if code <= 0.5 {
    code * code / 3.0
  } else {
    (((code - C) / A).exp() + B) / 12.0
  }
}

/// BT.2390 EETF in the PQ domain from a source peak to the SDR reference
/// white, returned as the output luminance in nits for an input luminance.
fn bt2390(nits: f32, peak: f32) -> f32 {
  let source_max = pq_oetf(peak);
  let target_max = pq_oetf(REFERENCE_WHITE);
  if source_max <= target_max || source_max <= 0.0 {
    return nits.min(REFERENCE_WHITE);
  }
  let max_lum = target_max / source_max;
  let ks = 1.5 * max_lum - 0.5;
  let e1 = (pq_oetf(nits) / source_max).clamp(0.0, 1.0);
  let e2 = if e1 <= ks || ks >= 1.0 {
    e1
  } else {
    let t = (e1 - ks) / (1.0 - ks);
    let (t2, t3) = (t * t, t * t * t);
    (2.0 * t3 - 3.0 * t2 + 1.0) * ks
      + (t3 - 2.0 * t2 + t) * (1.0 - ks)
      + (3.0 * t2 - 2.0 * t3) * max_lum
  };
  pq_eotf(e2 * source_max).min(REFERENCE_WHITE)
}

fn luminance_2020(r: f32, g: f32, b: f32) -> f32 {
  0.2627 * r + 0.6780 * g + 0.0593 * b
}

fn luminance_709(r: f32, g: f32, b: f32) -> f32 {
  0.2126 * r + 0.7152 * g + 0.0722 * b
}

impl ToneMapper {
  pub fn new(parameters: Parameters) -> Self {
    let peak = parameters.peak.clamp(REFERENCE_WHITE, MAX_PEAK);
    let hlg = parameters.transfer == Transfer::Hlg;
    let decode = table(|code| {
      if hlg {
        hlg_inverse_oetf(code)
      } else {
        pq_eotf(code)
      }
    });
    // BT.2100 OOTF for a 1000 nit display: L = 1000 · Yₛ^(γ−1) · E, γ = 1.2.
    let ootf = table(|root| HLG_PEAK * (root * root).powf(0.2));
    let output = table(|root| {
      let nits = root * root * peak;
      (bt2390(nits, peak) / REFERENCE_WHITE).powf(1.0 / 2.4)
    });
    let inverse_peak = 1.0 / peak;
    let grey = table(|code| {
      let light = lookup(&decode, code);
      let nits = if hlg {
        light * lookup(&ootf, light.sqrt())
      } else {
        light
      };
      lookup(&output, (nits * inverse_peak).sqrt())
    });
    let bits = parameters.bits.clamp(8, 16);
    let unit = (1u32 << (bits - 8)) as f32;
    let (luma_offset, luma_scale, chroma_scale) = if parameters.full_range {
      let max = ((1u32 << bits) - 1) as f32;
      (0.0, 1.0 / max, 1.0 / max)
    } else {
      (16.0 * unit, 1.0 / (219.0 * unit), 1.0 / (224.0 * unit))
    };
    let coefficients = match parameters.matrix {
      Matrix::Bt2020 => [1.4746, -0.164_553, -0.571_353, 1.8814],
      Matrix::Bt709 => [1.5748, -0.187_324, -0.468_124, 1.8556],
    };
    Self {
      parameters: Parameters { peak, ..parameters },
      decode,
      ootf,
      output,
      grey,
      inverse_peak,
      luma_offset,
      luma_scale,
      chroma_offset: 128.0 * unit,
      chroma_scale,
      coefficients,
    }
  }

  /// Converts `source` into planar 8-bit yuv420p BT.709, limited range, laid
  /// out as the Y plane followed by U and V. `output` must hold at least
  /// `width × height + 2 × ⌈width/2⌉ × ⌈height/2⌉` bytes.
  pub fn apply(&self, source: &Source, width: usize, height: usize, output: &mut [u8]) {
    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);
    let luma_len = width * height;
    let chroma_len = chroma_w * chroma_h;
    let (y_out, rest) = output[..luma_len + 2 * chroma_len].split_at_mut(luma_len);
    let (u_out, v_out) = rest.split_at_mut(chroma_len);
    let threads = thread::available_parallelism()
      .map_or(1, |n| n.get())
      .clamp(1, MAX_THREADS)
      .min(chroma_h.max(1));
    let band = chroma_h.div_ceil(threads).max(1);
    let y_bands = y_out.chunks_mut(2 * band * width);
    let u_bands = u_out.chunks_mut(band * chroma_w);
    let v_bands = v_out.chunks_mut(band * chroma_w);
    thread::scope(|scope| {
      for (index, ((y, u), v)) in y_bands.zip(u_bands).zip(v_bands).enumerate() {
        let first = index * band;
        scope.spawn(move || {
          let mut scratch = Scratch::new(width);
          for (row, (u, v)) in u
            .chunks_mut(chroma_w)
            .zip(v.chunks_mut(chroma_w))
            .enumerate()
          {
            let cy = first + row;
            let rows = (cy * 2 + 2).min(height) - cy * 2;
            let y = &mut y[row * 2 * width..(row * 2 + rows) * width];
            self.block_row(source, width, cy, y, u, v, &mut scratch);
          }
        });
      }
    });
  }

  /// Maps one chroma row: one or two luma rows of `width` samples into
  /// `y_out`, and one chroma pair per 2×2 block into `u_out` and `v_out`.
  ///
  /// The colour pipeline runs once per block at the block's mean luma with
  /// the block's chroma, which is the resolution the chroma has anyway. Each
  /// pixel's luma is the block result shifted along the grey curve by the
  /// pixel's own luma: exact for neutral and flat blocks, and within the
  /// chroma subsampling error elsewhere, at a quarter of the per-pixel cost.
  /// Each stage runs over whole rows so the arithmetic vectorises; only the
  /// table lookups stay scalar.
  #[allow(clippy::too_many_arguments)]
  fn block_row(
    &self,
    source: &Source,
    width: usize,
    cy: usize,
    y_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
    scratch: &mut Scratch,
  ) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
      // SAFETY: the features were detected on this CPU; the body holds only
      // portable code that the compiler may widen to AVX2.
      return unsafe { self.block_row_avx2(source, width, cy, y_out, u_out, v_out, scratch) };
    }
    self.block_row_portable(source, width, cy, y_out, u_out, v_out, scratch);
  }

  /// The row stages compiled for AVX2 and FMA. The executable stays usable
  /// on older processors, which take the portable copy.
  #[cfg(target_arch = "x86_64")]
  #[target_feature(enable = "avx2,fma")]
  #[allow(clippy::too_many_arguments)]
  unsafe fn block_row_avx2(
    &self,
    source: &Source,
    width: usize,
    cy: usize,
    y_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
    scratch: &mut Scratch,
  ) {
    self.block_row_portable(source, width, cy, y_out, u_out, v_out, scratch);
  }

  #[inline(always)]
  #[allow(clippy::too_many_arguments)]
  fn block_row_portable(
    &self,
    source: &Source,
    width: usize,
    cy: usize,
    y_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
    scratch: &mut Scratch,
  ) {
    let blocks = width.div_ceil(2);
    let rows = y_out.len() / width;
    let [cr_r, cb_g, cr_g, cb_b] = self.coefficients;
    let u_in = &source.u[cy * source.uv_pitch..cy * source.uv_pitch + blocks];
    let v_in = &source.v[cy * source.uv_pitch..cy * source.uv_pitch + blocks];
    let Scratch {
      luma,
      pixel_index,
      block_luma,
      r,
      g,
      b,
      index: [index_r, index_g, index_b],
      offsets: [r_off, g_off, b_off],
    } = scratch;
    let (luma, pixel_index) = (&mut luma[..width], &mut pixel_index[..width]);
    let block_luma = &mut block_luma[..blocks];
    let (r, g, b) = (&mut r[..blocks], &mut g[..blocks], &mut b[..blocks]);
    let (index_r, index_g, index_b) = (
      &mut index_r[..blocks],
      &mut index_g[..blocks],
      &mut index_b[..blocks],
    );
    let (r_off, g_off, b_off) = (
      &mut r_off[..blocks],
      &mut g_off[..blocks],
      &mut b_off[..blocks],
    );
    // Mean luma of each block, as a scaled code.
    block_luma.fill(0.0);
    for row in 0..rows {
      let ly = cy * 2 + row;
      let y_in = &source.y[ly * source.y_pitch..ly * source.y_pitch + width];
      for (sum, pair) in block_luma.iter_mut().zip(y_in.chunks(2)) {
        *sum += pair.iter().map(|y| *y as f32).sum::<f32>() / pair.len() as f32;
      }
    }
    for value in block_luma.iter_mut() {
      *value = (*value / rows as f32 - self.luma_offset) * self.luma_scale;
    }
    // Y'CbCr to R'G'B' codes, then to linear light in nits.
    for (((((r_off, g_off), b_off), u), v), luma) in r_off
      .iter_mut()
      .zip(g_off.iter_mut())
      .zip(b_off.iter_mut())
      .zip(u_in)
      .zip(v_in)
      .zip(&*block_luma)
    {
      let cb = (*u as f32 - self.chroma_offset) * self.chroma_scale;
      let cr = (*v as f32 - self.chroma_offset) * self.chroma_scale;
      *r_off = luma + cr_r * cr;
      *g_off = luma + cb_g * cb + cr_g * cr;
      *b_off = luma + cb_b * cb;
    }
    for (index, code) in [
      (&mut *index_r, &*r_off),
      (&mut *index_g, &*g_off),
      (&mut *index_b, &*b_off),
    ] {
      for (index, code) in index.iter_mut().zip(code) {
        *index = table_index(*code);
      }
    }
    gather(&self.decode, index_r, index_g, index_b, r, g, b);
    if self.parameters.transfer == Transfer::Hlg {
      for ((r, g), b) in r.iter_mut().zip(g.iter_mut()).zip(b.iter_mut()) {
        let gain = lookup(&self.ootf, luminance_2020(*r, *g, *b).sqrt());
        *r *= gain;
        *g *= gain;
        *b *= gain;
      }
    }
    // BT.709 linear light, kept inside the gamut at equal luminance.
    if self.parameters.wide_gamut {
      for ((r, g), b) in r.iter_mut().zip(g.iter_mut()).zip(b.iter_mut()) {
        (*r, *g, *b) = fit(
          1.660_491 * *r - 0.587_641 * *g - 0.072_85 * *b,
          -0.124_55 * *r + 1.132_9 * *g - 0.008_35 * *b,
          -0.018_15 * *r - 0.100_6 * *g + 1.118_75 * *b,
        );
      }
    }
    // Compress and encode each channel; a channel above the peak clamps to
    // white.
    for (index, channel) in [
      (&mut *index_r, &*r),
      (&mut *index_g, &*g),
      (&mut *index_b, &*b),
    ] {
      for (index, value) in index.iter_mut().zip(channel) {
        *index = table_index((value * self.inverse_peak).sqrt());
      }
    }
    gather(&self.output, index_r, index_g, index_b, r, g, b);
    // Block luma, chroma, and the block's place on the grey curve. The luma
    // offset goes into `r_off`: pixel luma = grey(pixel) + offset.
    for ((((((u, v), r), g), b), offset), luma) in u_out
      .iter_mut()
      .zip(v_out.iter_mut())
      .zip(&*r)
      .zip(&*g)
      .zip(&*b)
      .zip(r_off.iter_mut())
      .zip(&*block_luma)
    {
      let y = luminance_709(*r, *g, *b);
      *u = (128.0 + 224.0 * (b - y) * (1.0 / 1.8556) + 0.5).clamp(0.0, 255.0) as u8;
      *v = (128.0 + 224.0 * (r - y) * (1.0 / 1.5748) + 0.5).clamp(0.0, 255.0) as u8;
      *offset = y - lookup(&self.grey, *luma);
    }
    // Expand the block offsets to one per pixel, into the free luma buffer.
    let pixel_offset = &mut *luma;
    for (pair, offset) in pixel_offset.chunks_exact_mut(2).zip(&*r_off) {
      pair[0] = *offset;
      pair[1] = *offset;
    }
    if width % 2 == 1 {
      pixel_offset[width - 1] = r_off[width / 2];
    }
    for row in 0..rows {
      let ly = cy * 2 + row;
      let y_in = &source.y[ly * source.y_pitch..ly * source.y_pitch + width];
      let y_row = &mut y_out[row * width..(row + 1) * width];
      for (index, y) in pixel_index.iter_mut().zip(y_in) {
        *index = table_index((*y as f32 - self.luma_offset) * self.luma_scale);
      }
      // One lookup per pixel on the grey curve, shifted by its block.
      for ((y_out, index), offset) in y_row.iter_mut().zip(&*pixel_index).zip(&*pixel_offset) {
        let y = self.grey[*index as usize & (TABLE - 1)] + offset;
        *y_out = (16.0 + 219.0 * y + 0.5).clamp(16.0, 235.0) as u8;
      }
    }
  }
}

/// Looks three channels up in one pass so the loads overlap.
#[inline(always)]
fn gather(
  table: &Table,
  index_r: &[i32],
  index_g: &[i32],
  index_b: &[i32],
  r: &mut [f32],
  g: &mut [f32],
  b: &mut [f32],
) {
  let n = r
    .len()
    .min(g.len())
    .min(b.len())
    .min(index_r.len())
    .min(index_g.len())
    .min(index_b.len());
  let (r, g, b) = (&mut r[..n], &mut g[..n], &mut b[..n]);
  let (index_r, index_g, index_b) = (&index_r[..n], &index_g[..n], &index_b[..n]);
  for i in 0..n {
    r[i] = table[index_r[i] as usize & (TABLE - 1)];
    g[i] = table[index_g[i] as usize & (TABLE - 1)];
    b[i] = table[index_b[i] as usize & (TABLE - 1)];
  }
}

/// Per-thread row buffers reused across chroma rows: per pixel for luma,
/// per block for colour.
struct Scratch {
  luma: Vec<f32>,
  pixel_index: Vec<i32>,
  block_luma: Vec<f32>,
  r: Vec<f32>,
  g: Vec<f32>,
  b: Vec<f32>,
  index: [Vec<i32>; 3],
  offsets: [Vec<f32>; 3],
}

impl Scratch {
  fn new(width: usize) -> Self {
    let blocks = width.div_ceil(2);
    Self {
      luma: vec![0.0; width],
      pixel_index: vec![0; width],
      block_luma: vec![0.0; blocks],
      r: vec![0.0; blocks],
      g: vec![0.0; blocks],
      b: vec![0.0; blocks],
      index: [vec![0; blocks], vec![0; blocks], vec![0; blocks]],
      offsets: [vec![0.0; blocks], vec![0.0; blocks], vec![0.0; blocks]],
    }
  }
}

/// A signed result lets the conversion vectorise on SSE2, which has no
/// unsigned conversion; the clamp keeps it within the table.
#[inline(always)]
fn table_index(value: f32) -> i32 {
  (value.clamp(0.0, 1.0) * SCALE) as i32
}

/// Brings a linear BT.709 colour in nits inside the BT.709 gamut while
/// keeping its luminance. The gamut conversion gives negative channels for
/// colours BT.709 cannot show; they are pulled towards the colour's own
/// luminance until every channel is non-negative: saturation gives way.
#[inline(always)]
fn fit(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
  let low = r.min(g).min(b);
  let y = luminance_709(r, g, b).max(0.0);
  // Branch-free so the row loop vectorises: k is 1 for colours already in
  // gamut and 0 when the luminance is zero, where only black fits.
  let k = if low < 0.0 { y / (y - low) } else { 1.0 };
  (
    (y + (r - y) * k).max(0.0),
    (y + (g - y) * k).max(0.0),
    (y + (b - y) * k).max(0.0),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn parameters(transfer: Transfer, peak: f32) -> Parameters {
    Parameters {
      transfer,
      matrix: Matrix::Bt2020,
      wide_gamut: true,
      full_range: false,
      bits: 10,
      peak,
    }
  }

  /// A 2×2 grey frame of `nits` in 10-bit limited-range PQ.
  fn grey(nits: f32) -> u16 {
    (64.0 + 876.0 * pq_oetf(nits)).round() as u16
  }

  fn map(mapper: &ToneMapper, y: u16, u: u16, v: u16) -> (u8, u8, u8) {
    let ys = [y; 4];
    let source = Source {
      y: &ys,
      u: &[u],
      v: &[v],
      y_pitch: 2,
      uv_pitch: 1,
    };
    let mut out = [0; 6];
    mapper.apply(&source, 2, 2, &mut out);
    assert!(out[..4].iter().all(|&s| s == out[0]));
    (out[0], out[4], out[5])
  }

  #[test]
  fn transfer_functions_round_trip() {
    for nits in [0.1, 1.0, 100.0, 203.0, 1000.0, 4000.0] {
      let back = pq_eotf(pq_oetf(nits));
      assert!((back - nits).abs() / nits < 0.01, "{nits} -> {back}");
    }
    assert!((hlg_inverse_oetf(0.5) - 1.0 / 12.0).abs() < 1e-5);
    assert!((hlg_inverse_oetf(1.0) - 1.0).abs() < 1e-3);
  }

  #[test]
  fn black_white_and_grey_stay_neutral() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    assert_eq!(map(&mapper, 64, 512, 512), (16, 128, 128));
    // The BT.2390 knee for a 1000 nit source starts near 90 nits, so
    // reference white lands a little below SDR white and leaves room for
    // highlights: about 78 % linear, or code 214.
    let (white, cb, cr) = map(&mapper, grey(REFERENCE_WHITE), 512, 512);
    assert!((205..=225).contains(&white), "reference white gave {white}");
    assert_eq!((cb, cr), (128, 128));
    let (mid, cb, cr) = map(&mapper, grey(20.0), 512, 512);
    assert!(mid > 16 && mid < white);
    assert_eq!((cb, cr), (128, 128));
  }

  #[test]
  fn highlights_compress_monotonically_below_white() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    let mut previous = 0;
    for nits in [50.0, 150.0, 203.0, 300.0, 500.0, 800.0, 1000.0, 4000.0] {
      let (y, _, _) = map(&mapper, grey(nits), 512, 512);
      assert!(y >= previous, "{nits} nits gave {y} after {previous}");
      assert!(y <= 235);
      previous = y;
    }
    assert_eq!(previous, 235, "the peak and beyond reach SDR white");
    let (mid, _, _) = map(&mapper, grey(100.0), 512, 512);
    let (bright, _, _) = map(&mapper, grey(500.0), 512, 512);
    assert!(mid < 235 && bright > mid && bright < 235);
  }

  #[test]
  fn low_peak_sources_are_not_compressed() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 100.0));
    let (white, _, _) = map(&mapper, grey(REFERENCE_WHITE), 512, 512);
    assert_eq!(white, 235, "a source without highlights keeps white white");
    let (grey_100, _, _) = map(&mapper, grey(100.0), 512, 512);
    let expected = 16.0 + 219.0 * (100.0_f32 / REFERENCE_WHITE).powf(1.0 / 2.4);
    assert!(
      (grey_100 as f32 - expected).abs() <= 1.5,
      "{grey_100} vs {expected}"
    );
  }

  #[test]
  fn saturated_colour_stays_in_range_and_keeps_hue() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    // A saturated BT.2020 red of about 200 nits, outside the BT.709 gamut:
    // R' 0.6, G' and B' 0.3 in PQ code, as limited-range Y'CbCr.
    let (y, cb, cr) = map(&mapper, 396, 474, 646);
    assert!((16..=235).contains(&y));
    assert!(cr > 200 && cb < 160, "red keeps its chroma: {cb} {cr}");
  }

  #[test]
  fn hlg_maps_white_and_black() {
    let mapper = ToneMapper::new(parameters(Transfer::Hlg, 1000.0));
    assert_eq!(map(&mapper, 64, 512, 512), (16, 128, 128));
    let (white, cb, cr) = map(&mapper, 940, 512, 512);
    assert_eq!(white, 235);
    assert_eq!((cb, cr), (128, 128));
    // 75 % HLG signal is the nominal reference white of 203 nits and maps
    // like PQ reference white.
    let (reference, _, _) = map(&mapper, (64.0 + 876.0 * 0.75) as u16, 512, 512);
    assert!((205..=225).contains(&reference), "{reference}");
  }

  /// Timing aid: `cargo test --release bench_4k -- --ignored --nocapture`.
  #[test]
  #[ignore]
  fn bench_4k_frame() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    let (w, h) = (3840, 2160);
    let y = (0..w * h)
      .map(|i| 64 + (i % 876) as u16)
      .collect::<Vec<_>>();
    let u = (0..w * h / 4)
      .map(|i| 300 + (i % 400) as u16)
      .collect::<Vec<_>>();
    let v = (0..w * h / 4)
      .map(|i| 350 + (i % 300) as u16)
      .collect::<Vec<_>>();
    let source = Source {
      y: &y,
      u: &u,
      v: &v,
      y_pitch: w,
      uv_pitch: w / 2,
    };
    let mut out = vec![0; w * h * 3 / 2];
    let mut scratch = Scratch::new(w);
    let start = std::time::Instant::now();
    for cy in 0..h / 2 {
      let (y_out, rest) = out.split_at_mut(w * h);
      let (u_out, v_out) = rest.split_at_mut(w * h / 4);
      mapper.block_row(
        &source,
        w,
        cy,
        &mut y_out[cy * 2 * w..(cy * 2 + 2) * w],
        &mut u_out[cy * w / 2..(cy + 1) * w / 2],
        &mut v_out[cy * w / 2..(cy + 1) * w / 2],
        &mut scratch,
      );
    }
    let single = start.elapsed();
    let start = std::time::Instant::now();
    for _ in 0..10 {
      mapper.apply(&source, w, h, &mut out);
    }
    let threaded = start.elapsed() / 10;
    eprintln!(
      "4K frame: single thread {:.1} ms ({:.1} ns/px), threaded {:.1} ms",
      single.as_secs_f64() * 1000.0,
      single.as_secs_f64() * 1e9 / (w * h) as f64,
      threaded.as_secs_f64() * 1000.0
    );
  }

  #[test]
  fn pixels_follow_the_grey_curve_inside_a_block() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    let levels = [grey(5.0), grey(50.0), grey(203.0), grey(800.0)];
    let source = Source {
      y: &levels,
      u: &[512],
      v: &[512],
      y_pitch: 2,
      uv_pitch: 1,
    };
    let mut block = [0; 6];
    mapper.apply(&source, 2, 2, &mut block);
    for (i, level) in levels.iter().enumerate() {
      let (alone, _, _) = map(&mapper, *level, 512, 512);
      assert!(
        block[i].abs_diff(alone) <= 1,
        "pixel {i}: {} in a mixed block vs {alone} alone",
        block[i]
      );
    }
    assert!(block[0] < block[1] && block[1] < block[2] && block[2] < block[3]);
    assert_eq!(&block[4..], &[128, 128]);
  }

  #[test]
  fn odd_sizes_cover_every_sample() {
    let mapper = ToneMapper::new(parameters(Transfer::Pq, 1000.0));
    let (w, h) = (3, 3);
    let y = vec![grey(100.0); w * h];
    let u = vec![512; 4];
    let v = vec![512; 4];
    let source = Source {
      y: &y,
      u: &u,
      v: &v,
      y_pitch: w,
      uv_pitch: 2,
    };
    let mut out = vec![0; w * h + 8];
    mapper.apply(&source, w, h, &mut out);
    assert!(out[..9].iter().all(|&s| s == out[0] && s > 16));
    assert!(out[9..].iter().all(|&s| s == 128));
  }
}
