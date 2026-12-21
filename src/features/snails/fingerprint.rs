//! Picture fingerprints and the detail check. Pure functions, no Discord or database.
//!
//! How two pictures are compared (picked by the benchmark in the project files,
//! `image-match-bench/`):
//!
//! 1. **Fingerprint**: cut away flat borders, then take a 256-bit difference hash (dHash
//!    16×16) of the whole picture and of 80 shifted crops that keep 84–100% of each side.
//!    Two pictures match when one's whole picture is within [`MATCH_DISTANCE`] bits of the
//!    other's whole picture or one of its crops. That absorbs crops, which a single hash
//!    can't: cutting 10% off one side looks to a hash like a different picture.
//! 2. **Detail check**: many crops give look-alikes (a meme template with a new caption)
//!    many chances to match. So a match is confirmed by lining both pictures up at 64×64 and
//!    comparing them block by block: recompression changes every block a little, a new
//!    caption changes a few blocks a lot.

use std::sync::LazyLock;

use image::imageops::{self, FilterType};
use image::{DynamicImage, GrayImage};
use image_hasher::{HashAlg, Hasher, HasherConfig};

/// Bytes in one hash (16×16 bits).
pub const HASH_BYTES: usize = 32;
/// Hashes per picture: the whole picture, then the crops.
pub const HASHES: usize = 81;
/// Number of crop hashes per picture (`HASHES - 1`, excluding whole-picture `hash0`).
pub const CROPS: usize = HASHES - 1;
/// Raw uncompressed byte length of the 80 crop hashes.
pub const CROPS_BYTES: usize = CROPS * HASH_BYTES;
/// Two pictures are a candidate match at this many differing bits or fewer (out of 256).
pub const MATCH_DISTANCE: u32 = 41;
/// The detail check fails when any block differs by more than this.
pub const DETAIL_LIMIT: f32 = 0.5;
/// Only regions of about the same shape are compared: width/height may differ by about 6%.
const SHAPE_TOLERANCE: f32 = 0.06;
/// Pictures are shrunk to this longest side first; the hash only needs 16×17 pixels.
const WORK_SIZE: u32 = 256;

/// Crop positions along one side: (kept fraction, start). Crossing the two sides gives the
/// 81 regions, with the whole picture (1.0, 0.0) × (1.0, 0.0) first.
const AXIS: [(f32, f32); 9] = [
    (1.0, 0.0),
    (0.92, 0.0),
    (0.92, 0.04),
    (0.92, 0.08),
    (0.84, 0.0),
    (0.84, 0.04),
    (0.84, 0.08),
    (0.84, 0.12),
    (0.84, 0.16),
];

/// A region as fractions of the picture: (x, y, width, height).
type Region = (f32, f32, f32, f32);

static REGIONS: LazyLock<Vec<Region>> = LazyLock::new(|| {
    let mut regions = Vec::with_capacity(HASHES);
    for &(kx, sx) in &AXIS {
        for &(ky, sy) in &AXIS {
            regions.push((sx, sy, kx, ky));
        }
    }
    regions
});

/// [`SHAPE_TOLERANCE`] as bounds on the ratio of two shapes, so comparing needs no
/// logarithm: |ln(a/b)| <= t is the same as e^-t <= a/b <= e^t.
static SHAPE_RANGE: LazyLock<(f32, f32)> =
    LazyLock::new(|| ((-SHAPE_TOLERANCE).exp(), SHAPE_TOLERANCE.exp()));

/// Regions grouped by their distinct `w / h` crop aspect ratio (7 groups across all 81 regions).
struct RatioGroup {
    ratio: f32,
    indices: Vec<usize>,
}

fn build_ratio_groups(range: std::ops::Range<usize>) -> Vec<RatioGroup> {
    let mut groups: Vec<RatioGroup> = Vec::with_capacity(7);
    for i in range {
        let (_, _, w, h) = REGIONS[i];
        let ratio = w / h;
        if let Some(group) = groups.iter_mut().find(|g| (g.ratio - ratio).abs() < 1e-6) {
            group.indices.push(i);
        } else {
            groups.push(RatioGroup {
                ratio,
                indices: vec![i],
            });
        }
    }
    groups
}

static ALL_RATIO_GROUPS: LazyLock<Vec<RatioGroup>> =
    LazyLock::new(|| build_ratio_groups(0..HASHES));
static CROP_RATIO_GROUPS: LazyLock<Vec<RatioGroup>> =
    LazyLock::new(|| build_ratio_groups(1..HASHES));

static HASHER: LazyLock<Hasher> = LazyLock::new(|| {
    HasherConfig::new()
        .hash_alg(HashAlg::Gradient)
        .hash_size(16, 16)
        .resize_filter(FilterType::Triangle)
        .to_hasher()
});

/// A picture's fingerprint, as stored in the database.
#[derive(Debug, Clone, PartialEq)]
pub struct Fingerprint {
    /// Width / height of the whole picture after trimming.
    pub aspect: f32,
    /// [`HASHES`] hashes of [`HASH_BYTES`] each, the whole picture first.
    pub hashes: Vec<u8>,
}

impl Fingerprint {
    fn hash(&self, i: usize) -> &[u8] {
        &self.hashes[i * HASH_BYTES..(i + 1) * HASH_BYTES]
    }
}

/// Fingerprints a picture, reusing a single `GrayImage` pixel buffer across all 81 crops.
pub fn fingerprint(img: &DynamicImage) -> Fingerprint {
    let gray = prepare(img);
    let (w, h) = gray.dimensions();
    let mut hashes = Vec::with_capacity(HASHES * HASH_BYTES);
    let mut buf = Vec::with_capacity((w * h) as usize);
    for &region in REGIONS.iter() {
        let (cw, ch) = copy_crop_into(&gray, region, &mut buf);
        let crop_gray = GrayImage::from_raw(cw, ch, std::mem::take(&mut buf))
            .expect("crop buffer matches crop dimensions");
        let crop_dyn = DynamicImage::ImageLuma8(crop_gray);
        hashes.extend_from_slice(HASHER.hash_image(&crop_dyn).as_bytes());
        buf = crop_dyn.into_luma8().into_raw();
    }
    Fingerprint {
        aspect: w as f32 / h as f32,
        hashes,
    }
}

/// Aspect-ratio bounds `(min, max)` within which a stored picture's `aspect` can possibly
/// satisfy [`distance`]'s shape-tolerance check against a picture with `aspect`.
///
/// Accounts for the full `0.84..=1.0/0.84` crop ratios in [`AXIS`] and [`SHAPE_RANGE`]
/// (`e^-0.06..=e^0.06`), padded by `1e-5` to prevent floating-point boundary misses.
pub fn aspect_bounds(aspect: f32) -> (f32, f32) {
    if !aspect.is_finite() || aspect <= 0.0 {
        return (0.0, f32::MAX);
    }
    let (low_r, high_r) = *SHAPE_RANGE;
    let min = (aspect * 0.84 * low_r) * (1.0 - 1e-5);
    let max = ((aspect / 0.84) * high_r) * (1.0 + 1e-5);
    (min, if max.is_finite() { max } else { f32::MAX })
}

/// Computes [`aspect_bounds`] for each positive finite aspect, sorts by `min`, and merges
/// overlapping intervals so mixed portrait+landscape posts avoid scanning the middle gap.
pub fn merge_aspect_intervals(aspects: &[f32]) -> Vec<(f32, f32)> {
    let mut intervals: Vec<(f32, f32)> = aspects
        .iter()
        .copied()
        .filter(|&a| a.is_finite() && a > 0.0)
        .map(aspect_bounds)
        .collect();
    if intervals.is_empty() {
        return intervals;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f32, f32)> = Vec::with_capacity(intervals.len());
    for (min, max) in intervals {
        if let Some(last) = merged.last_mut()
            && min <= last.1
        {
            last.1 = last.1.max(max);
        } else {
            merged.push((min, max));
        }
    }
    merged
}

/// Pass 1 distance: compares all 81 regions of `a` against a stored whole-picture `hash0`,
/// checking only the 7 distinct crop aspect ratio groups and exiting early on `0`.
pub fn distance_checked_against_hash0(a: &Fingerprint, b_aspect: f32, b_hash0: &[u8]) -> u32 {
    if a.hashes.len() < HASHES * HASH_BYTES || b_hash0.len() != HASH_BYTES {
        return u32::MAX;
    }
    let (low, high) = *SHAPE_RANGE;
    let mut best = u32::MAX;
    for group in ALL_RATIO_GROUPS.iter() {
        if (low..=high).contains(&((a.aspect * group.ratio) / b_aspect)) {
            for &i in &group.indices {
                best = best.min(hamming(a.hash(i), b_hash0));
                if best == 0 {
                    return 0;
                }
            }
        }
    }
    best
}

/// Whether a stored picture with `b_aspect` has at least one crop ratio in `1..81` that
/// passes [`SHAPE_RANGE`] against `a_aspect`. Used in Pass 2 to skip decompressing `crops`
/// for aspect-incompatible rows.
pub fn crops_might_match_aspect(a_aspect: f32, b_aspect: f32) -> bool {
    let (low, high) = *SHAPE_RANGE;
    CROP_RATIO_GROUPS
        .iter()
        .any(|group| (low..=high).contains(&(a_aspect / (b_aspect * group.ratio))))
}

/// Pass 2 distance: compares the whole-picture hash `a[0]` against the 80 uncompressed crop
/// hashes `b_crops` (`CROPS_BYTES` = 2,560 bytes), checking only the 7 crop aspect ratio groups
/// and exiting early on `0`.
pub fn distance_whole_against_crops(a: &Fingerprint, b_aspect: f32, b_crops: &[u8]) -> u32 {
    if a.hashes.len() < HASH_BYTES || b_crops.len() < CROPS_BYTES {
        return u32::MAX;
    }
    let a0 = a.hash(0);
    let (low, high) = *SHAPE_RANGE;
    let mut best = u32::MAX;
    for group in CROP_RATIO_GROUPS.iter() {
        if (low..=high).contains(&(a.aspect / (b_aspect * group.ratio))) {
            for &j in &group.indices {
                let crop_idx = j - 1;
                let crop_hash = &b_crops[crop_idx * HASH_BYTES..(crop_idx + 1) * HASH_BYTES];
                best = best.min(hamming(a0, crop_hash));
                if best == 0 {
                    return 0;
                }
            }
        }
    }
    best
}

/// The closest pair of regions: the whole of one picture against the whole or a crop of the
/// other, in both directions. Lower is more alike; 0 is the same hash.
pub fn distance(a: &Fingerprint, b: &Fingerprint) -> u32 {
    if a.hashes.len() < HASHES * HASH_BYTES || b.hashes.len() < HASHES * HASH_BYTES {
        return u32::MAX;
    }
    let d1 = distance_checked_against_hash0(a, b.aspect, b.hash(0));
    if d1 == 0 {
        return 0;
    }
    d1.min(distance_whole_against_crops(
        a,
        b.aspect,
        &b.hashes[HASH_BYTES..HASHES * HASH_BYTES],
    ))
}

fn hamming(a: &[u8], b: &[u8]) -> u32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let (a_chunks, a_rem) = a.as_chunks::<8>();
    let (b_chunks, b_rem) = b.as_chunks::<8>();
    let mut total = 0u32;
    for (&ac, &bc) in a_chunks.iter().zip(b_chunks) {
        total += (u64::from_ne_bytes(ac) ^ u64::from_ne_bytes(bc)).count_ones();
    }
    for (x, y) in a_rem.iter().zip(b_rem) {
        total += (x ^ y).count_ones();
    }
    total
}

/// Grayscale, borders trimmed, shrunk to [`WORK_SIZE`].
fn prepare(img: &DynamicImage) -> GrayImage {
    let gray = trim(img.to_luma8());
    let (w, h) = gray.dimensions();
    if w.max(h) <= WORK_SIZE {
        return gray;
    }
    let scale = WORK_SIZE as f32 / w.max(h) as f32;
    let (nw, nh) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    imageops::resize(&gray, nw, nh, FilterType::Triangle)
}

/// Cuts away flat borders (letterboxing, bars around a screenshot): rows and columns whose
/// pixels all sit close to the top-left pixel's shade.
fn trim(gray: GrayImage) -> GrayImage {
    let (w, h) = gray.dimensions();
    if w == 0 || h == 0 {
        return gray;
    }
    let bg = gray.get_pixel(0, 0)[0] as i32;
    let flat = |x: u32, y: u32| (gray.get_pixel(x, y)[0] as i32 - bg).abs() < 12;
    let flat_row = |y: u32| (0..w).all(|x| flat(x, y));
    let flat_col = |x: u32, top: u32, bottom: u32| (top..bottom).all(|y| flat(x, y));
    let (mut top, mut bottom) = (0, h);
    while top < bottom && flat_row(top) {
        top += 1;
    }
    while bottom > top && flat_row(bottom - 1) {
        bottom -= 1;
    }
    let (mut left, mut right) = (0, w);
    while left < right && flat_col(left, top, bottom) {
        left += 1;
    }
    while right > left && flat_col(right - 1, top, bottom) {
        right -= 1;
    }
    // A mostly flat picture would be cut down to nearly nothing: leave it as it is. The
    // `max(1)` keeps a flat picture under 3 pixels on a side (a 1×1 pixel) from being cut
    // down to 0×0, which the crops can't handle.
    if bottom - top < (h / 3).max(1) || right - left < (w / 3).max(1) {
        return gray;
    }
    imageops::crop_imm(&gray, left, top, right - left, bottom - top).to_image()
}

/// Copies the sub-rectangle of `gray` covered by `region` into `buf`, returning `(width, height)`.
fn copy_crop_into(gray: &GrayImage, (x, y, w, h): Region, buf: &mut Vec<u8>) -> (u32, u32) {
    let (gw, gh) = (gray.width() as f32, gray.height() as f32);
    let left = ((gw * x) as u32).min(gray.width() - 1);
    let top = ((gh * y) as u32).min(gray.height() - 1);
    let width = ((gw * w) as u32).clamp(1, gray.width() - left);
    let height = ((gh * h) as u32).clamp(1, gray.height() - top);
    buf.clear();
    let src = gray.as_raw();
    let stride = gray.width() as usize;
    let row_len = width as usize;
    for row in top..top + height {
        let start = row as usize * stride + left as usize;
        buf.extend_from_slice(&src[start..start + row_len]);
    }
    (width, height)
}

// ---- Detail check ----

/// Side of the squares compared in the detail check.
const DETAIL_SIZE: u32 = 64;
/// Pixels in one 64×64 normalized detail square.
const SQUARE_LEN: usize = (DETAIL_SIZE * DETAIL_SIZE) as usize;
/// The squares are compared in this many blocks per side.
const BLOCKS: usize = 8;

#[cfg(test)]
/// Whether two pictures that matched by hash also match in their details.
pub fn same_details(a: &DynamicImage, b: &DynamicImage) -> bool {
    detail_difference(a, b) <= DETAIL_LIMIT
}

/// How much the most different block of two lined-up pictures differs, in standard
/// deviations of brightness. About 0.0–0.3 for a recompressed or resized copy, 0.5 and up
/// for a new caption or different text.
pub fn detail_difference(a: &DynamicImage, b: &DynamicImage) -> f32 {
    let (a, b) = (prepare(a), prepare(b));
    let whole = (0.0, 0.0, 1.0, 1.0);
    let mut a_whole = vec![0.0f32; SQUARE_LEN];
    let mut b_whole = vec![0.0f32; SQUARE_LEN];
    let mut scratch = vec![0.0f32; SQUARE_LEN];
    let mut fitted = vec![0.0f32; SQUARE_LEN];
    square_into(&a, whole, &mut a_whole);
    square_into(&b, whole, &mut b_whole);

    // Find the region of one picture that looks most like the whole of the other.
    let mut best: Option<(f32, bool, Region)> = None;
    for &region in REGIONS.iter() {
        square_into(&b, region, &mut scratch);
        let diff_b = mean_diff(&a_whole, &scratch);
        if best.is_none_or(|(d, _, _)| diff_b < d) {
            best = Some((diff_b, false, region));
        }
        square_into(&a, region, &mut scratch);
        let diff_a = mean_diff(&b_whole, &scratch);
        if best.is_none_or(|(d, _, _)| diff_a < d) {
            best = Some((diff_a, true, region));
        }
    }
    let (_, a_side, region) = best.expect("there are regions");

    // Nudge that region's edges for a closer fit, then compare block by block.
    let (cropped, target) = if a_side {
        (&a, &b_whole)
    } else {
        (&b, &a_whole)
    };
    refine_into(cropped, region, target, &mut scratch, &mut fitted);
    worst_block(&fitted, target)
}

/// Scales `region` into a 64×64 square in `out` (`SQUARE_LEN` elements), normalized to mean 0
/// and standard deviation 1 so brightness and contrast changes don't count.
fn square_into(gray: &GrayImage, (x, y, w, h): Region, out: &mut [f32]) {
    let (gw, gh) = (gray.width() as f32, gray.height() as f32);
    let left = ((gw * x) as u32).min(gray.width() - 1);
    let top = ((gh * y) as u32).min(gray.height() - 1);
    let width = ((gw * w) as u32).clamp(1, gray.width() - left);
    let height = ((gh * h) as u32).clamp(1, gray.height() - top);
    let view = imageops::crop_imm(gray, left, top, width, height);
    let small = imageops::resize(&*view, DETAIL_SIZE, DETAIL_SIZE, FilterType::Triangle);
    let mut sum = 0.0f32;
    for (dst, p) in out.iter_mut().zip(small.pixels()) {
        let v = p[0] as f32;
        *dst = v;
        sum += v;
    }
    let n = out.len() as f32;
    let mean = sum / n;
    let var = out.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / n;
    let denom = var.sqrt() + 1e-3;
    for v in out.iter_mut() {
        *v = (*v - mean) / denom;
    }
}

fn mean_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum::<f32>() / a.len() as f32
}

/// Moves the region's edges one at a time while the fit keeps improving, writing the best
/// normalized square into `out`.
fn refine_into(
    gray: &GrayImage,
    region: Region,
    target: &[f32],
    scratch: &mut [f32],
    out: &mut [f32],
) {
    // Work with edges (left, top, right, bottom) so each can move on its own.
    let (x, y, w, h) = region;
    let mut edges = [x, y, x + w, y + h];
    let to_region = |e: [f32; 4]| (e[0], e[1], e[2] - e[0], e[3] - e[1]);
    square_into(gray, to_region(edges), scratch);
    let mut best = mean_diff(scratch, target);
    for _ in 0..3 {
        let mut moved = false;
        for edge in 0..4 {
            for step in [-0.02, -0.01, -0.004, 0.004, 0.01, 0.02] {
                let mut e = edges;
                e[edge] = (e[edge] + step).clamp(0.0, 1.0);
                if e[2] - e[0] < 0.5 || e[3] - e[1] < 0.5 {
                    continue;
                }
                square_into(gray, to_region(e), scratch);
                let diff = mean_diff(scratch, target);
                if diff < best {
                    (best, edges, moved) = (diff, e, true);
                }
            }
        }
        if !moved {
            break;
        }
    }
    square_into(gray, to_region(edges), out);
}

/// The largest average difference in any of the 8×8 blocks.
fn worst_block(a: &[f32], b: &[f32]) -> f32 {
    let size = DETAIL_SIZE as usize;
    let block = size / BLOCKS;
    let mut sums = [0.0f32; BLOCKS * BLOCKS];
    for y in 0..size {
        for x in 0..size {
            sums[(y / block) * BLOCKS + x / block] += (a[y * size + x] - b[y * size + x]).abs();
        }
    }
    sums.iter()
        .fold(0.0, |m, s| m.max(s / (block * block) as f32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    /// A test picture with photo-like structure: broad waves plus finer detail, different
    /// everywhere. (Stripes only a few pixels wide would be smeared by JPEG and shrinking,
    /// which real pictures aren't made of.)
    fn picture(seed: u32, w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
            let v = |k: u32| {
                let (x, y, s) = (x as f32, y as f32, (seed + k) as f32);
                let broad = ((x * (0.9 + 0.3 * s) + y * (1.3 + 0.2 * s)) / 40.0).sin();
                let fine = ((x * (1.7 + 0.1 * s) - y * (0.8 + 0.4 * s)) / 12.0).cos();
                (128.0 + 80.0 * broad + 40.0 * fine) as u8
            };
            Rgb([v(0), v(1), v(2)])
        }))
    }

    fn jpeg(img: &DynamicImage, quality: u8) -> DynamicImage {
        let mut out = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
        img.to_rgb8().write_with_encoder(encoder).unwrap();
        image::load_from_memory(&out).unwrap()
    }

    #[test]
    fn fingerprint_shape() {
        let fp = fingerprint(&picture(1, 400, 300));
        assert_eq!(fp.hashes.len(), HASHES * HASH_BYTES);
        assert!((fp.aspect - 4.0 / 3.0).abs() < 0.02);
    }

    #[test]
    fn copies_match_and_others_dont() {
        let original = picture(1, 400, 300);
        let fp = fingerprint(&original);
        assert_eq!(distance(&fp, &fp), 0);

        let copies = [
            ("jpeg", jpeg(&original, 50)),
            ("half size", original.resize(200, 150, FilterType::Triangle)),
            ("10% off the left", original.crop_imm(40, 0, 360, 300)),
            ("8% off right and bottom", original.crop_imm(0, 0, 368, 276)),
        ];
        for (name, copy) in copies {
            let d = distance(&fp, &fingerprint(&copy));
            assert!(d <= MATCH_DISTANCE, "{name}: distance {d}");
            // The direction doesn't matter.
            assert_eq!(d, distance(&fingerprint(&copy), &fp), "{name}");
            assert!(
                same_details(&original, &copy),
                "{name}: {}",
                detail_difference(&original, &copy)
            );
        }

        let other = fingerprint(&picture(9, 400, 300));
        assert!(distance(&fp, &other) > MATCH_DISTANCE);
    }

    #[test]
    fn tiny_flat_pictures_dont_panic() {
        // These used to be trimmed down to 0×0 and panic in `crop`.
        for (w, h) in [(1, 1), (2, 2), (1, 300), (300, 1), (2, 500)] {
            let flat = DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([200, 30, 30])));
            assert_eq!(trim(flat.to_luma8()).dimensions(), (w, h), "{w}×{h}");
            let fp = fingerprint(&flat);
            assert_eq!(fp.hashes.len(), HASHES * HASH_BYTES, "{w}×{h}");
            detail_difference(&flat, &picture(1, 400, 300));
        }
    }

    #[test]
    fn shape_range_matches_the_logarithm() {
        let (low, high) = *SHAPE_RANGE;
        for step in 0..=4000 {
            let ratio = 0.8 + step as f32 * 0.0001;
            // Right at the edge, rounding may differ; no real picture lands there.
            if (ratio - low).abs() < 1e-5 || (ratio - high).abs() < 1e-5 {
                continue;
            }
            assert_eq!(
                (low..=high).contains(&ratio),
                ratio.ln().abs() <= SHAPE_TOLERANCE,
                "{ratio}"
            );
        }
    }

    #[test]
    fn a_new_caption_fails_the_detail_check() {
        let original = picture(1, 400, 300);
        let mut captioned = original.to_rgb8();
        // A white bar with black "text" across the bottom fifth.
        for y in 240..290 {
            for x in 20..380 {
                let ink = (x / 6 + y / 9) % 3 == 0;
                captioned.put_pixel(
                    x,
                    y,
                    if ink {
                        Rgb([0, 0, 0])
                    } else {
                        Rgb([255, 255, 255])
                    },
                );
            }
        }
        let captioned = DynamicImage::ImageRgb8(captioned);
        assert!(
            !same_details(&original, &captioned),
            "{}",
            detail_difference(&original, &captioned)
        );
    }

    #[test]
    fn trim_removes_flat_borders() {
        let inner = picture(2, 200, 100).to_luma8();
        let mut boxed = GrayImage::from_pixel(260, 160, image::Luma([0]));
        imageops::replace(&mut boxed, &inner, 30, 30);
        let trimmed = trim(boxed);
        // The test picture's own edge pixels may be dark enough to trim a row or two.
        assert!(
            trimmed.width() >= 196 && trimmed.width() <= 200,
            "{}",
            trimmed.width()
        );
        assert!(
            trimmed.height() >= 96 && trimmed.height() <= 100,
            "{}",
            trimmed.height()
        );
        // A flat picture stays as it is.
        let flat = GrayImage::from_pixel(50, 50, image::Luma([7]));
        assert_eq!(trim(flat).dimensions(), (50, 50));
    }

    #[test]
    fn aspect_bounds_cover_all_distance_matches() {
        for &a_aspect in &[0.25f32, 0.5, 9.0 / 16.0, 1.0, 4.0 / 3.0, 16.0 / 9.0, 4.0] {
            let fp_a = Fingerprint {
                aspect: a_aspect,
                hashes: vec![0; HASHES * HASH_BYTES],
            };
            let (min_b, max_b) = aspect_bounds(a_aspect);
            for step in 1..=500 {
                let b_aspect = step as f32 * 0.02;
                let fp_b = Fingerprint {
                    aspect: b_aspect,
                    hashes: vec![0; HASHES * HASH_BYTES],
                };
                if distance(&fp_a, &fp_b) < u32::MAX {
                    assert!(
                        b_aspect >= min_b && b_aspect <= max_b,
                        "aspect {b_aspect} matched {a_aspect} outside bounds ({min_b}, {max_b})"
                    );
                }
            }
        }
        assert_eq!(aspect_bounds(0.0), (0.0, f32::MAX));
        assert_eq!(aspect_bounds(-1.0), (0.0, f32::MAX));
        assert_eq!(aspect_bounds(f32::NAN), (0.0, f32::MAX));
        assert_eq!(aspect_bounds(f32::INFINITY), (0.0, f32::MAX));
    }

    #[test]
    fn merge_aspect_intervals_keeps_disjoint_and_merges_overlapping() {
        assert!(merge_aspect_intervals(&[]).is_empty());
        assert!(merge_aspect_intervals(&[0.0, -2.0, f32::NAN]).is_empty());

        // Portrait (0.5) and wide landscape (3.0) stay disjoint instead of scanning 1.0..1.5.
        let disjoint = merge_aspect_intervals(&[3.0, 0.5, -1.0]);
        assert_eq!(disjoint.len(), 2);
        assert!(disjoint[0].1 < disjoint[1].0);

        // Two close square-ish aspects merge into a single interval.
        let merged = merge_aspect_intervals(&[1.05, 1.0, 0.98]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].0, aspect_bounds(0.98).0);
        assert_eq!(merged[0].1, aspect_bounds(1.05).1);
    }

    #[test]
    fn hamming_matches_byte_reference() {
        for len in [0, 1, 7, 8, 9, 31, HASH_BYTES] {
            let a: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let b: Vec<u8> = (0..len).map(|i| (i * 53 + 7) as u8).collect();
            let expected: u32 = a.iter().zip(&b).map(|(x, y)| (x ^ y).count_ones()).sum();
            assert_eq!(hamming(&a, &b), expected, "len={len}");
        }
    }

    /// Reference implementation of the original 81-pair `distance()` loop for parity testing.
    fn legacy_distance(a: &Fingerprint, b: &Fingerprint) -> u32 {
        let (low, high) = *SHAPE_RANGE;
        let aspect_of = |fp: &Fingerprint, i: usize| {
            let (_, _, w, h) = REGIONS[i];
            fp.aspect * w / h
        };
        let mut best = u32::MAX;
        let mut try_pair = |a: &Fingerprint, i: usize, b: &Fingerprint, j: usize| {
            if (low..=high).contains(&(aspect_of(a, i) / aspect_of(b, j))) {
                best = best.min(hamming(a.hash(i), b.hash(j)));
            }
        };
        try_pair(a, 0, b, 0);
        for i in 1..HASHES {
            try_pair(a, 0, b, i);
            try_pair(a, i, b, 0);
        }
        best
    }

    #[test]
    fn ratio_groups_and_two_pass_distance_match_legacy_bit_for_bit() {
        assert_eq!(ALL_RATIO_GROUPS.len(), 7);
        assert_eq!(CROP_RATIO_GROUPS.len(), 7);
        assert_eq!(
            ALL_RATIO_GROUPS
                .iter()
                .map(|g| g.indices.len())
                .sum::<usize>(),
            HASHES
        );
        assert_eq!(
            CROP_RATIO_GROUPS
                .iter()
                .map(|g| g.indices.len())
                .sum::<usize>(),
            CROPS
        );

        let samples = [
            fingerprint(&picture(1, 400, 300)),
            fingerprint(&picture(1, 400, 300).crop_imm(40, 0, 360, 300)),
            fingerprint(&picture(1, 400, 300).crop_imm(0, 0, 368, 276)),
            fingerprint(&picture(2, 300, 400)),
            fingerprint(&picture(3, 500, 500)),
            fingerprint(&picture(4, 600, 200)),
        ];
        for (idx_a, a) in samples.iter().enumerate() {
            for (idx_b, b) in samples.iter().enumerate() {
                let legacy = legacy_distance(a, b);
                let d1 = distance_checked_against_hash0(a, b.aspect, b.hash(0));
                let d2 = distance_whole_against_crops(a, b.aspect, &b.hashes[HASH_BYTES..]);
                let two_pass = d1.min(d2);
                assert_eq!(
                    two_pass, legacy,
                    "parity mismatch for ({idx_a}, {idx_b}): d1={d1}, d2={d2}, legacy={legacy}"
                );
                assert_eq!(distance(a, b), legacy);
                if d2 < u32::MAX {
                    assert!(crops_might_match_aspect(a.aspect, b.aspect));
                }
            }
        }
    }
}
