//! Signals pand works out itself, from what it already stores. No model
//! server is called:
//!
//!   color-light   `color-light-craft-v1`, 48 numbers for every image: colour
//!                 (OKLab), the luminance curve, palette harmony, and how
//!                 the subject stands against the background. From the
//!                 pixels and the segment stage's person outlines.
//!   pose-geo      `pose-depth-geo-v1`, 48 numbers for an image with a
//!                 person or a face: framing, head angle and gaze, posture,
//!                 depth. From the pose, face, depth and segment records.
//!   face-primary  `buffalo-l-primary-v1`, the main face's 512-number
//!                 identity vector, filed under the image's id so an image
//!                 can be scored by it.
//!
//! Each lands as an Embedding record in an index named by its model, like
//! every other vector. An image with no person or no face gets a reference
//! with no record, so it counts as done and is not asked again.
//!
//! The numbers are stored raw, not scaled to unit length: one large number
//! would shrink the rest. Whoever learns from them standardises each one.
//! The name of every number is in the `.json` beside the vector. A change
//! to any recipe here is a new model name (`-v2`), never an edit in place.

use anyhow::{anyhow, Context, Result};
use image::{GrayImage, RgbImage};
use std::collections::BTreeMap;

use crate::Pan;

/// Short side the pixels are reduced to before measuring.
const SHORT_SIDE: u32 = 256;
/// A pose keypoint counts as seen at this score or above. rtmw-x-l's
/// scores are not 0-1: over a few hundred detected people the median sat
/// near 6 and the 10th percentile between 2 and 3.
pub const KP_MIN: f32 = 2.0;
/// A pose keypoint this close to the frame's edge (share of the side) is
/// not seen.
const EDGE_MARGIN: f32 = 0.02;
/// A segment region counts as the subject at this score or above.
const REGION_MIN: f32 = 0.5;

// ---- what is read back from the graph ---------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Region {
    pub descriptor: String,
    pub score: f32,
    pub polygon: Vec<(f32, f32)>,
    pub bbox: Option<[f32; 4]>,
}

#[derive(Debug, Clone, Default)]
pub struct FaceRec {
    pub id: String,
    pub bbox: [f32; 4],
    pub score: f32,
    pub landmarks: Vec<(f32, f32)>,
    /// pitch, yaw, roll in degrees.
    pub head_pose: Option<[f32; 3]>,
}

fn nums(s: &str) -> Vec<f32> {
    s.split(',').filter_map(|v| v.trim().parse().ok()).collect()
}

fn points(s: &str) -> Vec<(f32, f32)> {
    s.split(';')
        .filter_map(|p| {
            let v = nums(p);
            (v.len() >= 2).then(|| (v[0], v[1]))
        })
        .collect()
}

fn bbox4(s: &str) -> Option<[f32; 4]> {
    let v = nums(s);
    (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]])
}

pub fn parse_keypoints(s: &str) -> Vec<[f32; 3]> {
    s.split(';')
        .filter_map(|p| {
            let v = nums(p);
            (v.len() == 3).then(|| [v[0], v[1], v[2]])
        })
        .collect()
}

pub fn region_of(f: &BTreeMap<String, String>) -> Region {
    Region {
        descriptor: f.get("descriptor").cloned().unwrap_or_default(),
        score: f.get("score").and_then(|s| s.parse().ok()).unwrap_or(0.0),
        polygon: f.get("polygon").map(|p| points(p)).unwrap_or_default(),
        bbox: f.get("bbox").and_then(|b| bbox4(b)),
    }
}

pub fn face_of(id: &str, f: &BTreeMap<String, String>) -> Option<FaceRec> {
    Some(FaceRec {
        id: id.to_string(),
        bbox: bbox4(f.get("bbox")?)?,
        score: f.get("score").and_then(|s| s.parse().ok()).unwrap_or(0.0),
        landmarks: f.get("landmarks").map(|p| points(p)).unwrap_or_default(),
        head_pose: f.get("headPose").map(|h| nums(h)).filter(|v| v.len() == 3).map(|v| [v[0], v[1], v[2]]),
    })
}

/// The main face: the largest box times the detector's score. The same rule
/// picks the face for `buffalo-l-primary-v1` and `face-affect-v1`.
pub fn primary_by(boxes: &[([f32; 4], f32)]) -> Option<usize> {
    let weight = |(b, s): &([f32; 4], f32)| ((b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0)) * s.max(0.0);
    (0..boxes.len()).max_by(|a, b| weight(&boxes[*a]).total_cmp(&weight(&boxes[*b])))
}

pub fn primary_face(faces: &[FaceRec]) -> Option<&FaceRec> {
    let boxes: Vec<_> = faces.iter().map(|f| (f.bbox, f.score)).collect();
    primary_by(&boxes).map(|i| &faces[i])
}

// ---- the small grid everything is measured on -------------------------------

struct Grid {
    w: usize,
    h: usize,
    /// small pixels per original pixel
    scale: f32,
}

impl Grid {
    fn for_size(w: u32, h: u32) -> (Grid, u32, u32) {
        let short = w.min(h).max(1);
        let s = (SHORT_SIDE as f32 / short as f32).min(1.0);
        let gw = ((w as f32 * s).round() as u32).max(1);
        let gh = ((h as f32 * s).round() as u32).max(1);
        (Grid { w: gw as usize, h: gh as usize, scale: gw as f32 / w.max(1) as f32 }, gw, gh)
    }
    fn n(&self) -> usize {
        self.w * self.h
    }
}

fn inside(poly: &[(f32, f32)], x: f32, y: f32) -> bool {
    let mut c = false;
    let n = poly.len();
    let mut j = n.wrapping_sub(1);
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            c = !c;
        }
        j = i;
    }
    c
}

/// Rasterise outlines (original pixels) onto the grid.
fn mask_of_polygons(g: &Grid, polys: &[&Vec<(f32, f32)>]) -> Vec<bool> {
    let mut m = vec![false; g.n()];
    for poly in polys {
        if poly.len() < 3 {
            continue;
        }
        let sp: Vec<(f32, f32)> = poly.iter().map(|(x, y)| (x * g.scale, y * g.scale)).collect();
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in &sp {
            x0 = x0.min(*x);
            y0 = y0.min(*y);
            x1 = x1.max(*x);
            y1 = y1.max(*y);
        }
        let (xa, xb) = (x0.floor().max(0.0) as usize, (x1.ceil() as usize).min(g.w));
        let (ya, yb) = (y0.floor().max(0.0) as usize, (y1.ceil() as usize).min(g.h));
        for y in ya..yb {
            for x in xa..xb {
                if !m[y * g.w + x] && inside(&sp, x as f32 + 0.5, y as f32 + 0.5) {
                    m[y * g.w + x] = true;
                }
            }
        }
    }
    m
}

fn mask_of_box(g: &Grid, b: [f32; 4]) -> Vec<bool> {
    let mut m = vec![false; g.n()];
    let (xa, ya) = ((b[0] * g.scale).max(0.0) as usize, (b[1] * g.scale).max(0.0) as usize);
    let (xb, yb) = (((b[2] * g.scale).ceil() as usize).min(g.w), ((b[3] * g.scale).ceil() as usize).min(g.h));
    for y in ya..yb {
        for x in xa..xb {
            m[y * g.w + x] = true;
        }
    }
    m
}

/// The subject: person outlines, else face outlines. None = no subject found.
fn subject_mask(g: &Grid, regions: &[Region]) -> Option<Vec<bool>> {
    for want in ["person", "face"] {
        let polys: Vec<&Vec<(f32, f32)>> = regions
            .iter()
            .filter(|r| r.descriptor == want && r.score >= REGION_MIN && r.polygon.len() >= 3)
            .map(|r| &r.polygon)
            .collect();
        if !polys.is_empty() {
            let m = mask_of_polygons(g, &polys);
            if m.iter().any(|v| *v) {
                return Some(m);
            }
        }
    }
    None
}

/// The middle 35% of the area, for an image with no subject outline.
fn centre_mask(g: &Grid) -> Vec<bool> {
    let f = 0.35f32.sqrt();
    let (bw, bh) = (g.w as f32 * f, g.h as f32 * f);
    let (x0, y0) = ((g.w as f32 - bw) / 2.0, (g.h as f32 - bh) / 2.0);
    let mut m = vec![false; g.n()];
    for y in 0..g.h {
        for x in 0..g.w {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            m[y * g.w + x] = fx >= x0 && fx < x0 + bw && fy >= y0 && fy < y0 + bh;
        }
    }
    m
}

// ---- small statistics -------------------------------------------------------

fn mean_of(v: impl Iterator<Item = f32>) -> f32 {
    let (mut s, mut n) = (0f64, 0usize);
    for x in v {
        s += x as f64;
        n += 1;
    }
    if n == 0 { 0.0 } else { (s / n as f64) as f32 }
}

fn std_of(v: &[f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let m = mean_of(v.iter().copied());
    (v.iter().map(|x| (x - m) * (x - m)).sum::<f32>() / v.len() as f32).sqrt()
}

fn var_of(v: &[f32]) -> f32 {
    let s = std_of(v);
    s * s
}

/// Percentile of an unsorted slice (sorted copy), 0.0 when empty.
fn pct(v: &[f32], p: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f32::total_cmp);
    s[((p * (s.len() - 1) as f32).round() as usize).min(s.len() - 1)]
}

fn select(v: &[f32], m: &[bool], want: bool) -> Vec<f32> {
    v.iter().zip(m).filter(|(_, b)| **b == want).map(|(x, _)| *x).collect()
}

// ---- colour --------------------------------------------------------------

fn srgb_to_linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// OKLab (Björn Ottosson, 2020) from 8-bit sRGB.
fn oklab(lut: &[f32; 256], r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (lut[r as usize], lut[g as usize], lut[b as usize]);
    let l = 0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b;
    let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
    let s = 0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b;
    let (l, m, s) = (l.cbrt(), m.cbrt(), s.cbrt());
    (
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    )
}

/// The names of `color-light-craft-v1`'s 48 numbers, in order.
pub const COLOR_NAMES: [&str; 48] = [
    // OKLab colour (12)
    "l_mean", "a_mean", "b_mean", "l_std", "a_std", "b_std",
    "warm_share", "high_chroma_frac", "colorfulness", "chroma_p10", "chroma_p50", "chroma_p90",
    // luminance curve (13)
    "lum_bin_0", "lum_bin_1", "lum_bin_2", "lum_bin_3", "lum_bin_4",
    "lum_bin_5", "lum_bin_6", "lum_bin_7", "lum_bin_8", "lum_bin_9",
    "dynamic_range", "shadow_crush_frac", "highlight_clip_frac",
    // palette harmony (6)
    "hue_entropy", "dominant_hue_share", "complementary_energy", "split_complementary_energy",
    "monochrome_score", "skin_warmth",
    // subject against background, and optical craft (17)
    "subject_bg_lum_delta", "subject_bg_chroma_delta", "subject_bg_lab_distance",
    "subject_bg_sharpness_log_ratio", "rim_light_log_ratio", "subject_sharpness_log",
    "micro_contrast", "noise_estimate", "edge_density",
    "weight_balance_left_right", "weight_balance_top_bottom",
    "subject_area_frac", "subject_cx", "subject_cy", "subject_lum_std", "background_lum_std",
    "subject_mask_used",
];

pub const COLOR_MODEL: &str = "color-light-craft-v1";

/// `color-light-craft-v1` from the full-size pixels and the image's segment
/// regions (coordinates in the same pixels).
pub fn color_light_craft_v1(rgb: &RgbImage, regions: &[Region]) -> Vec<f32> {
    let (g, gw, gh) = Grid::for_size(rgb.width(), rgb.height());
    let small = if (gw, gh) == rgb.dimensions() {
        rgb.clone()
    } else {
        image::imageops::thumbnail(rgb, gw, gh)
    };
    let mut lut = [0f32; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = srgb_to_linear(i as u8);
    }
    let n = g.n();
    let (mut ll, mut aa, mut bb, mut cc, mut hh) =
        (Vec::with_capacity(n), Vec::with_capacity(n), Vec::with_capacity(n), Vec::with_capacity(n), Vec::with_capacity(n));
    let (mut rg, mut yb) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for p in small.pixels() {
        let [r, gr, b] = p.0;
        let (l, a, bq) = oklab(&lut, r, gr, b);
        ll.push(l.clamp(0.0, 1.0));
        aa.push(a);
        bb.push(bq);
        cc.push((a * a + bq * bq).sqrt());
        hh.push(bq.atan2(a));
        rg.push(r as f32 - gr as f32);
        yb.push(0.5 * (r as f32 + gr as f32) - b as f32);
    }
    let mut out = Vec::with_capacity(48);

    // OKLab colour
    out.extend([mean_of(ll.iter().copied()), mean_of(aa.iter().copied()), mean_of(bb.iter().copied())]);
    out.extend([std_of(&ll), std_of(&aa), std_of(&bb)]);
    // Of the coloured pixels (chroma 0.02 and up; near-greys have no
    // meaningful hue), the share of chroma on the warm side.
    let csum: f32 = cc.iter().filter(|c| **c >= 0.02).sum::<f32>().max(1e-9);
    let warm: f32 = (0..n).filter(|i| cc[*i] >= 0.02 && aa[*i] + bb[*i] > 0.0).map(|i| cc[i]).sum();
    out.push(warm / csum);
    out.push(cc.iter().filter(|c| **c > 0.1).count() as f32 / n as f32);
    let (srg, syb) = (std_of(&rg), std_of(&yb));
    let (mrg, myb) = (mean_of(rg.iter().copied()), mean_of(yb.iter().copied()));
    out.push(((srg * srg + syb * syb).sqrt() + 0.3 * (mrg * mrg + myb * myb).sqrt()) / 100.0);
    out.extend([pct(&cc, 0.10), pct(&cc, 0.50), pct(&cc, 0.90)]);

    // luminance curve
    let mut bins = [0f32; 10];
    for l in &ll {
        bins[((l * 10.0) as usize).min(9)] += 1.0;
    }
    out.extend(bins.iter().map(|b| b / n as f32));
    out.push(pct(&ll, 0.95) - pct(&ll, 0.05));
    out.push(ll.iter().filter(|l| **l < 0.02).count() as f32 / n as f32);
    out.push(ll.iter().filter(|l| **l > 0.98).count() as f32 / n as f32);

    // palette harmony: a 12-bin hue histogram weighted by chroma
    let mut hue = [0f32; 12];
    let (mut vx, mut vy, mut wsum) = (0f32, 0f32, 0f32);
    for i in 0..n {
        if cc[i] < 0.02 {
            continue;
        }
        let t = hh[i].rem_euclid(std::f32::consts::TAU);
        hue[((t / std::f32::consts::TAU * 12.0) as usize).min(11)] += cc[i];
        vx += cc[i] * hh[i].cos();
        vy += cc[i] * hh[i].sin();
        wsum += cc[i];
    }
    let hs: f32 = hue.iter().sum();
    if hs > 0.0 {
        for v in hue.iter_mut() {
            *v /= hs;
        }
    }
    let entropy: f32 = -hue.iter().filter(|p| **p > 0.0).map(|p| p * p.ln()).sum::<f32>() / 12f32.ln();
    out.push(entropy);
    out.push(hue.iter().cloned().fold(0.0, f32::max));
    out.push((0..12).map(|h| hue[h] * hue[(h + 6) % 12]).sum());
    out.push((0..12).map(|h| hue[h] * 0.5 * (hue[(h + 5) % 12] + hue[(h + 7) % 12])).sum());
    out.push(if wsum > 0.0 { (vx * vx + vy * vy).sqrt() / wsum } else { 0.0 });

    // the subject
    let found = subject_mask(&g, regions);
    let used = found.is_some();
    let subj = found.unwrap_or_else(|| centre_mask(&g));
    // skin: warm, moderately saturated, mid-light pixels inside the subject
    let skin: Vec<f32> = (0..n)
        .filter(|i| {
            let deg = hh[*i].to_degrees();
            subj[*i] && (0.02..0.2).contains(&cc[*i]) && (20.0..90.0).contains(&deg) && (0.3..0.9).contains(&ll[*i])
        })
        .map(|i| aa[i] + bb[i])
        .collect();
    out.push(if skin.len() * 100 >= n { mean_of(skin.iter().copied()) } else { 0.0 });

    // laplacian and gradient on L
    let (w, h) = (g.w, g.h);
    let at = |x: usize, y: usize| ll[y * w + x];
    let mut lap = vec![0f32; n];
    let mut grad = vec![0f32; n];
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let c = at(x, y);
            lap[y * w + x] = 4.0 * c - at(x - 1, y) - at(x + 1, y) - at(x, y - 1) - at(x, y + 1);
            let gx = at(x + 1, y) - at(x - 1, y);
            let gy = at(x, y + 1) - at(x, y - 1);
            grad[y * w + x] = (gx * gx + gy * gy).sqrt() * 0.5;
        }
    }
    let bg_any = subj.iter().any(|v| !*v);
    let (ls, lb) = (select(&ll, &subj, true), select(&ll, &subj, false));
    let (cs, cb) = (select(&cc, &subj, true), select(&cc, &subj, false));
    let lab_mean = |want: bool| {
        let pick = |v: &Vec<f32>| mean_of(v.iter().zip(&subj).filter(|(_, b)| **b == want).map(|(x, _)| *x));
        (pick(&ll), pick(&aa), pick(&bb))
    };
    let ((l1, a1, b1), (l2, a2, b2)) = (lab_mean(true), lab_mean(false));
    let (lap_s, lap_b) = (select(&lap, &subj, true), select(&lap, &subj, false));
    let (vs, vb) = (var_of(&lap_s), var_of(&lap_b));
    out.push(if bg_any { mean_of(ls.iter().copied()) - mean_of(lb.iter().copied()) } else { 0.0 });
    out.push(if bg_any { mean_of(cs.iter().copied()) - mean_of(cb.iter().copied()) } else { 0.0 });
    out.push(if bg_any { ((l1 - l2).powi(2) + (a1 - a2).powi(2) + (b1 - b2).powi(2)).sqrt() } else { 0.0 });
    out.push(if bg_any { ((vs + 1e-6) / (vb + 1e-6)).ln() } else { 0.0 });
    // rim: the band of subject pixels within two of the edge, against the rest
    let mut band = vec![false; n];
    for y in 0..h {
        for x in 0..w {
            if !subj[y * w + x] {
                continue;
            }
            'look: for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 || !subj[ny as usize * w + nx as usize] {
                        band[y * w + x] = true;
                        break 'look;
                    }
                }
            }
        }
    }
    let rim = mean_of((0..n).filter(|i| band[*i]).map(|i| ll[i]));
    let core: Vec<f32> = (0..n).filter(|i| subj[*i] && !band[*i]).map(|i| ll[i]).collect();
    out.push(if core.is_empty() { 0.0 } else { ((rim + 0.01) / (mean_of(core.iter().copied()) + 0.01)).ln() });
    out.push((vs + 1e-6).log10());
    let abs_lap: Vec<f32> = lap.iter().map(|v| v.abs()).collect();
    out.push(mean_of(abs_lap.iter().copied()));
    out.push(pct(&abs_lap, 0.5));
    out.push(grad.iter().filter(|v| **v > 0.1).count() as f32 / n as f32);
    // visual weight: distance from the mean lightness plus chroma
    let lm = mean_of(ll.iter().copied());
    let (mut left, mut right, mut top, mut bottom) = (0f32, 0f32, 0f32, 0f32);
    for y in 0..h {
        for x in 0..w {
            let wgt = (ll[y * w + x] - lm).abs() + cc[y * w + x];
            if (x as f32 + 0.5) < w as f32 / 2.0 { left += wgt } else { right += wgt }
            if (y as f32 + 0.5) < h as f32 / 2.0 { top += wgt } else { bottom += wgt }
        }
    }
    let tot = (left + right).max(1e-9);
    out.push((left - right) / tot);
    out.push((top - bottom) / tot);
    let area = subj.iter().filter(|v| **v).count() as f32;
    out.push(area / n as f32);
    let (mut sx, mut sy) = (0f32, 0f32);
    for y in 0..h {
        for x in 0..w {
            if subj[y * w + x] {
                sx += x as f32 + 0.5;
                sy += y as f32 + 0.5;
            }
        }
    }
    out.push(if area > 0.0 { sx / area / w as f32 - 0.5 } else { 0.0 });
    out.push(if area > 0.0 { sy / area / h as f32 - 0.5 } else { 0.0 });
    out.push(std_of(&ls));
    out.push(std_of(&lb));
    out.push(if used { 1.0 } else { 0.0 });
    debug_assert_eq!(out.len(), 48);
    out.iter().map(|v| if v.is_finite() { *v } else { 0.0 }).collect()
}

// ---- pose, depth and geometry -----------------------------------------------

/// The names of `pose-depth-geo-v1`'s 48 numbers, in order.
pub const GEO_NAMES: [&str; 48] = [
    // framing (12)
    "person_count", "subject_cx", "subject_cy", "subject_w", "subject_h", "subject_area",
    "headroom", "thirds_distance", "tier_close_up", "tier_portrait", "tier_half_body", "tier_full_body",
    // head and gaze (14)
    "yaw_sin", "yaw_cos", "pitch_sin", "pitch_cos", "roll_sin", "roll_cos",
    "direct_gaze", "averted_gaze", "look_side", "eye_level", "eye_line_tilt",
    "face_area", "face_confidence", "profile_view",
    // posture (12)
    "shoulder_tilt", "hip_tilt", "shoulder_hip_twist", "torso_lean", "shoulder_to_torso",
    "arm_openness", "hand_near_face", "symmetry", "thigh_drop", "body_visible_frac",
    "upper_visible", "lower_visible",
    // depth (10)
    "subject_depth", "face_depth", "background_depth", "subject_bg_depth_gap", "subject_depth_iqr",
    "depth_range", "depth_mean", "nearer_than_subject_frac", "head_to_torso", "depth_present",
];

pub const GEO_MODEL: &str = "pose-depth-geo-v1";

type Kp = [f32; 3];

fn seen(p: &[Kp], i: usize) -> Option<(f32, f32)> {
    p.get(i).filter(|k| k[2] >= KP_MIN).map(|k| (k[0], k[1]))
}

fn body_seen(p: &[Kp]) -> usize {
    (0..17).filter(|i| seen(p, *i).is_some()).count()
}

fn kp_box(p: &[Kp]) -> Option<[f32; 4]> {
    let pts: Vec<(f32, f32)> = (0..p.len()).filter_map(|i| seen(p, i)).collect();
    if pts.len() < 2 {
        return None;
    }
    let x0 = pts.iter().map(|q| q.0).fold(f32::MAX, f32::min);
    let y0 = pts.iter().map(|q| q.1).fold(f32::MAX, f32::min);
    let x1 = pts.iter().map(|q| q.0).fold(f32::MIN, f32::max);
    let y1 = pts.iter().map(|q| q.1).fold(f32::MIN, f32::max);
    Some([x0, y0, x1, y1])
}

fn area(b: [f32; 4]) -> f32 {
    (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0)
}

fn mid(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// A line's tilt from level, in units of 90 degrees, -1..1.
fn tilt(a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    dy.atan2(dx.abs().max(1e-6)).to_degrees() / 90.0
}

/// `pose-depth-geo-v1`. None when the image has neither a person nor a face.
/// `depth`: the stored map, bright = near (any size; it is resized).
pub fn pose_depth_geo_v1(
    w: u32,
    h: u32,
    persons: &[Vec<Kp>],
    faces: &[FaceRec],
    regions: &[Region],
    depth: Option<&GrayImage>,
) -> Option<Vec<f32>> {
    // A keypoint outside the frame, or on its edge, is the pose model's
    // guess at a part the picture cut off: not seen. A kneeling figure cut
    // below the knees comes back with both ankles on the bottom edge, at
    // scores above the seen threshold.
    let (mx, my) = (w as f32 * EDGE_MARGIN, h as f32 * EDGE_MARGIN);
    let (x1, y1) = (w as f32 - mx, h as f32 - my);
    let in_frame: Vec<Vec<Kp>> = persons
        .iter()
        .map(|p| {
            p.iter()
                .map(|k| if k[0] >= mx && k[1] >= my && k[0] < x1 && k[1] < y1 { *k } else { [k[0], k[1], 0.0] })
                .collect()
        })
        .collect();
    let people: Vec<(&Vec<Kp>, [f32; 4])> = in_frame
        .iter()
        .filter(|p| body_seen(p) >= 3)
        .filter_map(|p| kp_box(p).map(|b| (p, b)))
        .collect();
    let person = people.iter().max_by(|a, b| area(a.1).total_cmp(&area(b.1)));
    let face = primary_face(faces);
    if person.is_none() && face.is_none() {
        return None;
    }
    let (fw, fh) = (w.max(1) as f32, h.max(1) as f32);
    let subject = person.map(|p| p.1).or(face.map(|f| f.bbox)).expect("one is present");
    let kps: &[Kp] = person.map(|p| p.0.as_slice()).unwrap_or(&[]);
    let mut out = Vec::with_capacity(48);

    // framing
    out.push((people.len().max(faces.len()).min(5)) as f32 / 5.0);
    let (scx, scy) = ((subject[0] + subject[2]) / 2.0 / fw, (subject[1] + subject[3]) / 2.0 / fh);
    out.extend([scx - 0.5, scy - 0.5]);
    out.extend([(subject[2] - subject[0]) / fw, (subject[3] - subject[1]) / fh, area(subject) / (fw * fh)]);
    let head_top = face
        .map(|f| f.bbox[1])
        .or_else(|| (0..5).filter_map(|i| seen(kps, i)).map(|q| q.1).reduce(f32::min))
        .unwrap_or(subject[1]);
    out.push((head_top / fh).clamp(0.0, 1.0));
    let focus = face
        .map(|f| ((f.bbox[0] + f.bbox[2]) / 2.0 / fw, (f.bbox[1] + f.bbox[3]) / 2.0 / fh))
        .unwrap_or((scx, scy));
    let thirds = [(1.0 / 3.0, 1.0 / 3.0), (2.0 / 3.0, 1.0 / 3.0), (1.0 / 3.0, 2.0 / 3.0), (2.0 / 3.0, 2.0 / 3.0)];
    out.push(thirds.iter().map(|t| dist(focus, *t)).fold(f32::MAX, f32::min));
    let any = |ix: &[usize]| ix.iter().any(|i| seen(kps, *i).is_some());
    // Full-body needs the ankles: a kneeling figure cut off below the
    // knees shows its knees and would otherwise read as full-body.
    let tier = if any(&[15, 16]) {
        3
    } else if any(&[11, 12, 13, 14]) {
        2
    } else if any(&[5, 6]) {
        1
    } else {
        0
    };
    for t in 0..4 {
        out.push(if t == tier { 1.0 } else { 0.0 });
    }

    // head and gaze
    match face {
        Some(f) => {
            let [pitch, yaw, roll] = f.head_pose.unwrap_or([0.0; 3]);
            for deg in [yaw, pitch, roll] {
                let r = deg.to_radians();
                out.extend([r.sin(), r.cos()]);
            }
            out.push(yaw.to_radians().cos().max(0.0) * pitch.to_radians().cos().max(0.0));
            out.push(((yaw * yaw + pitch * pitch).sqrt() / 90.0).min(2.0));
            out.push((yaw / 90.0).clamp(-1.0, 1.0));
            let eyes = (f.landmarks.first().copied(), f.landmarks.get(1).copied());
            match eyes {
                (Some(l), Some(r)) => {
                    out.push(mid(l, r).1 / fh);
                    out.push(tilt(l, r));
                }
                _ => out.extend([(f.bbox[1] + f.bbox[3]) / 2.0 / fh, 0.0]),
            }
            out.push(area(f.bbox) / (fw * fh));
            out.push(f.score.max(1e-3));
            out.push(if yaw.abs() > 60.0 { 1.0 } else { 0.0 });
        }
        None => out.extend([0f32; 14]),
    }

    // posture
    let (ls, rs, lh, rh) = (seen(kps, 5), seen(kps, 6), seen(kps, 11), seen(kps, 12));
    let shoulder_w = match (ls, rs) {
        (Some(a), Some(b)) => dist(a, b),
        _ => 0.0,
    };
    let torso = match (ls, rs, lh, rh) {
        (Some(a), Some(b), Some(c), Some(d)) => Some((mid(a, b), mid(c, d))),
        _ => None,
    };
    let torso_len = torso.map(|(s, hp)| dist(s, hp)).unwrap_or(0.0);
    let st = match (ls, rs) {
        (Some(a), Some(b)) => tilt(a, b),
        _ => 0.0,
    };
    let ht = match (lh, rh) {
        (Some(a), Some(b)) => tilt(a, b),
        _ => 0.0,
    };
    out.extend([st, ht, if ls.is_some() && rs.is_some() && lh.is_some() && rh.is_some() { st - ht } else { 0.0 }]);
    out.push(torso.map(|(s, hp)| (s.0 - hp.0).atan2(hp.1 - s.1).to_degrees() / 90.0).unwrap_or(0.0));
    out.push(if torso_len > 0.0 { (shoulder_w / torso_len).min(3.0) } else { 0.0 });
    out.push(match (seen(kps, 9), seen(kps, 10)) {
        (Some(a), Some(b)) if shoulder_w > 0.0 => (dist(a, b) / shoulder_w / 4.0).min(1.0),
        _ => 0.0,
    });
    let face_c = face
        .map(|f| ((f.bbox[0] + f.bbox[2]) / 2.0, (f.bbox[1] + f.bbox[3]) / 2.0))
        .or_else(|| seen(kps, 0));
    let reach = face
        .map(|f| ((f.bbox[2] - f.bbox[0]) + (f.bbox[3] - f.bbox[1])) / 2.0)
        .unwrap_or(shoulder_w * 0.6);
    let hands = [9usize, 10].into_iter().chain(91..133);
    out.push(match face_c {
        Some(c) if reach > 0.0 && hands.filter_map(|i| seen(kps, i)).any(|q| dist(q, c) < reach) => 1.0,
        _ => 0.0,
    });
    out.push(match (ls, rs) {
        (Some(a), Some(b)) if shoulder_w > 0.0 => {
            let m = mid(a, b).0;
            let pairs = [(7, 8), (9, 10)];
            let d: Vec<f32> = pairs
                .iter()
                .filter_map(|(l, r)| Some(((seen(kps, *l)?.0 - m).abs() - (seen(kps, *r)?.0 - m).abs()).abs()))
                .collect();
            if d.is_empty() { 0.0 } else { 1.0 - (mean_of(d.into_iter()) / shoulder_w).min(1.0) }
        }
        _ => 0.0,
    });
    let thigh: Vec<f32> = [(11, 13), (12, 14)]
        .iter()
        .filter_map(|(hp, kn)| Some((seen(kps, *kn)?.1 - seen(kps, *hp)?.1).abs()))
        .collect();
    out.push(if torso_len > 0.0 && !thigh.is_empty() { (mean_of(thigh.into_iter()) / torso_len / 2.0).min(1.0) } else { 0.0 });
    out.push(body_seen(kps) as f32 / 17.0);
    out.push(if ls.is_some() && rs.is_some() { 1.0 } else { 0.0 });
    out.push(if any(&[13, 14]) { 1.0 } else { 0.0 });

    // depth
    match depth {
        Some(map) => {
            let (g, gw, gh) = Grid::for_size(w, h);
            let small = image::imageops::resize(map, gw, gh, image::imageops::FilterType::Triangle);
            let d: Vec<f32> = small.pixels().map(|p| p.0[0] as f32 / 255.0).collect();
            let subj = subject_mask(&g, regions)
                .filter(|_| person.is_some())
                .unwrap_or_else(|| mask_of_box(&g, subject));
            let ds = select(&d, &subj, true);
            let db = select(&d, &subj, false);
            let sm = pct(&ds, 0.5);
            let fm = face.map(|f| pct(&select(&d, &mask_of_box(&g, f.bbox), true), 0.5)).unwrap_or(0.0);
            let bm = pct(&db, 0.5);
            out.extend([sm, fm, bm, if db.is_empty() { 0.0 } else { sm - bm }]);
            out.push(pct(&ds, 0.75) - pct(&ds, 0.25));
            out.push(pct(&d, 0.95) - pct(&d, 0.05));
            out.push(mean_of(d.iter().copied()));
            out.push(d.iter().filter(|v| **v > sm).count() as f32 / d.len().max(1) as f32);
        }
        None => out.extend([0f32; 8]),
    }
    out.push(match face {
        Some(f) if torso_len > 0.0 => ((f.bbox[3] - f.bbox[1]) / torso_len / 2.0).min(1.0),
        _ => 0.0,
    });
    out.push(if depth.is_some() { 1.0 } else { 0.0 });
    debug_assert_eq!(out.len(), 48);
    Some(out.iter().map(|v| if v.is_finite() { *v } else { 0.0 }).collect())
}

// ---- reading an image's records ---------------------------------------------

impl Pan {
    /// Every record one model wrote for an image under one reference
    /// property: record id (bare) and its fields by local name.
    pub fn records_of(
        &self,
        id: &str,
        ref_local: &str,
        model: &str,
    ) -> Result<Vec<(String, BTreeMap<String, String>)>> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let q = format!(
            "SELECT ?r ?p ?o WHERE {{ <{}> pan:{ref_local} ?d . ?d pan:enrichmentModel {} ; pan:item ?r . ?r ?p ?o }}",
            subject.as_str(),
            serde_json::to_string(model)?,
        );
        let mut by: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        if let oxigraph::sparql::QueryResults::Solutions(sols) = self.query(&q)? {
            for sol in sols {
                let sol = sol?;
                let (Some(r), Some(p), Some(o)) = (sol.get("r"), sol.get("p"), sol.get("o")) else { continue };
                let p = crate::term_str(p);
                let Some(local) = p.strip_prefix(crate::config::PAN_NS) else { continue };
                by.entry(crate::bare_id(&crate::term_str(r)))
                    .or_default()
                    .insert(local.to_string(), crate::term_str(o));
            }
        }
        Ok(by.into_iter().collect())
    }

    /// Whether this model's reference exists on the image (a run happened,
    /// even one that found nothing).
    fn has_run(&self, id: &str, ref_local: &str, model: &str) -> Result<bool> {
        let Some(subject) = self.subject_for(id)? else { return Ok(false) };
        let q = format!(
            "ASK {{ <{}> pan:{ref_local} ?d . ?d pan:enrichmentModel {} }}",
            subject.as_str(),
            serde_json::to_string(model)?,
        );
        Ok(matches!(self.query(&q)?, oxigraph::sparql::QueryResults::Boolean(true)))
    }

    /// Record "this image has nothing for this model": a vectorData
    /// reference with no record, so the stage counts it done.
    pub fn write_no_vector(&self, id: &str, model: &str) -> Result<String> {
        self.write_enrichment(id, crate::PanLayout::STAGE_EMBED, "vectorData", model, &[], Default::default())
    }

    fn write_signal(&self, id: &str, model: &str, v: &[f32], names: &[&str], inputs: serde_json::Value) -> Result<String> {
        let mut details = serde_json::Map::new();
        details.insert("model".into(), model.into());
        details.insert("provider".into(), "pand".into());
        details.insert("precision".into(), "fp32-cpu".into());
        if !names.is_empty() {
            details.insert("features".into(), serde_json::json!(names));
        }
        details.insert("inputs".into(), inputs);
        self.write_embedding(id, model, model, v, &details)
    }

    /// The color-light stage for one image. `segment_model` names the
    /// segment run whose person outlines mark the subject.
    pub fn run_color_light(&self, id: &str, bytes: &[u8], segment_model: &str) -> Result<()> {
        let rgb = image::load_from_memory(bytes).context("decode the stored image")?.to_rgb8();
        let regions: Vec<Region> =
            self.records_of(id, "regionData", segment_model)?.iter().map(|(_, f)| region_of(f)).collect();
        let v = color_light_craft_v1(&rgb, &regions);
        self.write_signal(
            id,
            COLOR_MODEL,
            &v,
            &COLOR_NAMES,
            serde_json::json!({ "segment": segment_model, "width": rgb.width(), "height": rgb.height() }),
        )
        .map(|_| ())
    }

    /// The pose-geo stage for one image.
    pub fn run_pose_geo(
        &self,
        id: &str,
        bytes: &[u8],
        pose_model: &str,
        face_model: &str,
        depth_model: &str,
        segment_model: &str,
    ) -> Result<()> {
        let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()?
            .into_dimensions()
            .context("read the stored image's size")?;
        let persons: Vec<Vec<Kp>> = self
            .records_of(id, "poseData", pose_model)?
            .iter()
            .filter_map(|(_, f)| f.get("keypoints").map(|k| parse_keypoints(k)))
            .collect();
        let faces: Vec<FaceRec> = self
            .records_of(id, crate::face::REF_LOCAL, face_model)?
            .iter()
            .filter_map(|(rid, f)| face_of(rid, f))
            .collect();
        let regions: Vec<Region> =
            self.records_of(id, "regionData", segment_model)?.iter().map(|(_, f)| region_of(f)).collect();
        let depth = match self
            .records_of(id, crate::depth::REF_LOCAL, depth_model)?
            .iter()
            .find_map(|(_, f)| f.get(crate::depth::F_MAP_PATH).cloned())
        {
            Some(rel) => {
                let abs = self.layout.abs(&rel);
                Some(image::open(&abs).with_context(|| format!("read depth map {}", abs.display()))?.to_luma8())
            }
            None => None,
        };
        match pose_depth_geo_v1(w, h, &persons, &faces, &regions, depth.as_ref()) {
            Some(v) => self
                .write_signal(
                    id,
                    GEO_MODEL,
                    &v,
                    &GEO_NAMES,
                    serde_json::json!({
                        "pose": pose_model, "face": face_model, "depth": depth_model, "segment": segment_model,
                        "persons": persons.len(), "faces": faces.len(), "keypoint_min_score": KP_MIN,
                    }),
                )
                .map(|_| ()),
            None => self.write_no_vector(id, GEO_MODEL).map(|_| ()),
        }
    }

    /// The face-primary stage for one image: the main face's vector from
    /// `face_model`'s index, under the image's id.
    pub fn run_face_primary(&self, id: &str, face_model: &str, model: &str) -> Result<()> {
        let faces: Vec<FaceRec> = self
            .records_of(id, crate::face::REF_LOCAL, face_model)?
            .iter()
            .filter_map(|(rid, f)| face_of(rid, f))
            .collect();
        let Some(f) = primary_face(&faces) else {
            if !self.has_run(id, crate::face::REF_LOCAL, face_model)? {
                return Err(anyhow!("the face stage has not run on {id}"));
            }
            return self.write_no_vector(id, model).map(|_| ());
        };
        let v = self
            .stored_vector(&f.id, face_model)?
            .ok_or_else(|| anyhow!("face {} has no vector in index {face_model}", f.id))?;
        self.write_signal(
            id,
            model,
            &v,
            &[],
            serde_json::json!({ "face": face_model, "face_id": f.id, "faces": faces.len(), "rule": "largest box times score" }),
        )
        .map(|_| ())
    }
}

// ---- face affect (the server's answer, read here) -----------------------------

/// The expression model `face-affect-v1` was built on; an answer naming any
/// other is refused (the index would mix two spaces).
pub const AFFECT_MODEL: &str = "hsemotion/enet_b0_8_va_mtl";
/// The eight expression probabilities, in the order they are stored.
pub const AFFECT_EXPRESSIONS: [&str; 8] =
    ["anger", "contempt", "disgust", "fear", "happiness", "neutral", "sadness", "surprise"];
pub const AFFECT_FEATURES: usize = 1280;

/// `face-affect-v1` from a face answer asked with `affect=true`: the main
/// face's 1280 features, then valence, arousal and the eight expression
/// probabilities (1290 numbers). Ok(None): no face with an affect reading.
pub fn affect_vector(answer: &serde_json::Value) -> Result<Option<(Vec<f32>, serde_json::Value)>> {
    let faces = answer.get("faces").and_then(|f| f.as_array()).ok_or_else(|| anyhow!("face answer has no faces list"))?;
    let boxes: Vec<([f32; 4], f32)> = faces
        .iter()
        .map(|f| {
            let b: Vec<f32> = f
                .get("bbox")
                .and_then(|b| b.as_array())
                .map(|b| b.iter().filter_map(|v| v.as_f64()).map(|v| v as f32).collect())
                .unwrap_or_default();
            let s = f.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0) as f32;
            (if b.len() == 4 { [b[0], b[1], b[2], b[3]] } else { [0.0; 4] }, s)
        })
        .collect();
    let Some(i) = primary_by(&boxes) else { return Ok(None) };
    let Some(a) = faces[i].get("affect") else { return Ok(None) };
    let num = |k: &str| a.get(k).and_then(|v| v.as_f64()).ok_or_else(|| anyhow!("affect has no {k}"));
    let feats: Vec<f32> = a
        .get("features")
        .and_then(|f| f.as_array())
        .ok_or_else(|| anyhow!("affect has no features"))?
        .iter()
        .map(|v| v.as_f64().map(|x| x as f32).ok_or_else(|| anyhow!("affect feature is not a number")))
        .collect::<Result<_>>()?;
    if feats.len() != AFFECT_FEATURES {
        return Err(anyhow!("affect has {} features, face-affect-v1 needs {AFFECT_FEATURES}", feats.len()));
    }
    let mut v = feats;
    v.push(num("valence")? as f32);
    v.push(num("arousal")? as f32);
    let ex = a.get("expression").ok_or_else(|| anyhow!("affect has no expression"))?;
    for k in AFFECT_EXPRESSIONS {
        v.push(ex.get(k).and_then(|x| x.as_f64()).ok_or_else(|| anyhow!("expression has no {k}"))? as f32);
    }
    let mut kept = a.clone();
    if let Some(o) = kept.as_object_mut() {
        o.remove("features");
    }
    // Every face the server read, not only the main one: its box, score
    // and reading, without the 1280 features (only the main face's go
    // into the vector). Kept so a later reader needs no second call.
    let every_face: Vec<serde_json::Value> = faces
        .iter()
        .map(|f| {
            let mut reading = f.get("affect").cloned().unwrap_or(serde_json::Value::Null);
            if let Some(o) = reading.as_object_mut() {
                o.remove("features");
            }
            serde_json::json!({ "bbox": f.get("bbox"), "score": f.get("score"), "affect": reading })
        })
        .collect();
    let summary = serde_json::json!({
        "affect_model": answer.get("affect_model"),
        "face_index": i,
        "faces": faces.len(),
        "bbox": faces[i].get("bbox"),
        "affect": kept,
        "every_face": every_face,
        "layout": "1280 features, valence, arousal, anger, contempt, disgust, fear, happiness, neutral, sadness, surprise",
    });
    Ok(Some((v, summary)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(desc: &str, poly: &[(f32, f32)]) -> Region {
        Region { descriptor: desc.into(), score: 0.9, polygon: poly.to_vec(), bbox: None }
    }

    #[test]
    fn colour_reads_a_lit_subject_on_a_dark_ground() {
        // A bright warm square on near-black.
        let img = RgbImage::from_fn(400, 300, |x, y| {
            if (150..250).contains(&x) && (100..200).contains(&y) { image::Rgb([230, 150, 90]) } else { image::Rgb([10, 10, 14]) }
        });
        let regs = [region("person", &[(150.0, 100.0), (250.0, 100.0), (250.0, 200.0), (150.0, 200.0)])];
        let v = color_light_craft_v1(&img, &regs);
        assert_eq!(v.len(), COLOR_NAMES.len());
        let f = |n: &str| v[COLOR_NAMES.iter().position(|x| *x == n).unwrap()];
        assert!(f("subject_bg_lum_delta") > 0.4, "lit subject: {}", f("subject_bg_lum_delta"));
        assert!(f("subject_mask_used") == 1.0);
        assert!((f("subject_area_frac") - 1.0 / 12.0).abs() < 0.02, "{}", f("subject_area_frac"));
        assert!(f("subject_cx").abs() < 0.02 && f("subject_cy").abs() < 0.02);
        assert!(f("warm_share") > 0.9);
        // OKLab lightness of sRGB 10 is about 0.14: the second bin.
        assert!(f("lum_bin_1") > 0.8, "mostly near-black: {}", f("lum_bin_1"));
        let bins: f32 = (0..10).map(|i| f(&format!("lum_bin_{i}"))).sum();
        assert!((bins - 1.0).abs() < 1e-4);

        // No outline: the centre stands in, and says so.
        let v = color_light_craft_v1(&img, &[]);
        assert_eq!(v[COLOR_NAMES.iter().position(|x| *x == "subject_mask_used").unwrap()], 0.0);
        assert!(v.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn colour_survives_a_flat_and_a_tiny_image() {
        let flat = RgbImage::from_pixel(50, 50, image::Rgb([128, 128, 128]));
        let v = color_light_craft_v1(&flat, &[]);
        assert!(v.iter().all(|x| x.is_finite()));
        let tiny = RgbImage::from_pixel(1, 1, image::Rgb([255, 0, 0]));
        assert_eq!(color_light_craft_v1(&tiny, &[]).len(), 48);
    }

    fn person(pts: &[(usize, f32, f32)]) -> Vec<Kp> {
        let mut p = vec![[0.0, 0.0, 0.0]; 133];
        for (i, x, y) in pts {
            p[*i] = [*x, *y, 8.0];
        }
        p
    }

    #[test]
    fn geometry_of_a_standing_person_facing_the_camera() {
        // nose, shoulders, hips, knees, ankles, wrists out wide.
        let p = person(&[
            (0, 500.0, 200.0), (5, 560.0, 300.0), (6, 440.0, 300.0), (11, 540.0, 550.0), (12, 460.0, 550.0),
            (13, 540.0, 750.0), (14, 460.0, 750.0), (15, 540.0, 950.0), (16, 460.0, 950.0),
            (9, 700.0, 500.0), (10, 300.0, 500.0),
        ]);
        let face = FaceRec {
            id: "f1".into(),
            bbox: [460.0, 140.0, 540.0, 250.0],
            score: 0.9,
            landmarks: vec![(480.0, 190.0), (520.0, 190.0)],
            head_pose: Some([0.0, 0.0, 0.0]),
        };
        let depth = GrayImage::from_fn(100, 100, |x, _| image::Luma([if (28..72).contains(&x) { 230 } else { 40 }]));
        let v = pose_depth_geo_v1(1000, 1000, &[p], &[face], &[], Some(&depth)).unwrap();
        assert_eq!(v.len(), GEO_NAMES.len());
        let f = |n: &str| v[GEO_NAMES.iter().position(|x| *x == n).unwrap()];
        assert_eq!(f("tier_full_body"), 1.0);
        assert!((f("direct_gaze") - 1.0).abs() < 1e-6);
        assert!(f("shoulder_tilt").abs() < 1e-6 && f("torso_lean").abs() < 1e-6);
        assert!(f("arm_openness") > 0.5);
        assert!(f("symmetry") > 0.99);
        assert!(f("subject_bg_depth_gap") > 0.5, "the person stands out: {}", f("subject_bg_depth_gap"));
        assert_eq!(f("depth_present"), 1.0);
        assert_eq!(f("face_confidence"), 0.9);
    }

    #[test]
    fn a_knee_below_the_frame_is_not_seen() {
        let p = person(&[(0, 50.0, 10.0), (5, 60.0, 30.0), (6, 40.0, 30.0), (11, 58.0, 80.0), (12, 42.0, 80.0), (13, 58.0, 130.0)]);
        let v = pose_depth_geo_v1(100, 100, &[p], &[], &[], None).unwrap();
        assert_eq!(v[GEO_NAMES.iter().position(|x| *x == "tier_half_body").unwrap()], 1.0);
    }

    #[test]
    fn geometry_needs_a_person_or_a_face() {
        assert!(pose_depth_geo_v1(100, 100, &[], &[], &[], None).is_none());
        // Two keypoints is not a person.
        let few = person(&[(0, 10.0, 10.0), (5, 20.0, 20.0)]);
        assert!(pose_depth_geo_v1(100, 100, &[few], &[], &[], None).is_none());
        // A face alone is enough: a close-up.
        let face = FaceRec { id: "f".into(), bbox: [10.0, 10.0, 90.0, 90.0], score: 0.8, ..Default::default() };
        let v = pose_depth_geo_v1(100, 100, &[], &[face], &[], None).unwrap();
        assert_eq!(v[GEO_NAMES.iter().position(|x| *x == "tier_close_up").unwrap()], 1.0);
        assert_eq!(v[GEO_NAMES.iter().position(|x| *x == "depth_present").unwrap()], 0.0);
    }

    #[test]
    fn the_main_face_is_the_largest_box_times_score() {
        let mk = |b: [f32; 4], s: f32| FaceRec { id: format!("{s}"), bbox: b, score: s, ..Default::default() };
        let faces = [mk([0.0, 0.0, 10.0, 10.0], 0.9), mk([0.0, 0.0, 30.0, 30.0], 0.5), mk([0.0, 0.0, 31.0, 31.0], 0.1)];
        assert_eq!(primary_face(&faces).unwrap().id, "0.5");
        assert!(primary_face(&[]).is_none());
    }

    #[test]
    fn affect_reads_the_main_faces_numbers_in_order() {
        let feats: Vec<f32> = (0..1280).map(|i| i as f32).collect();
        let answer = serde_json::json!({
            "affect_model": AFFECT_MODEL,
            "faces": [
                { "bbox": [0, 0, 5, 5], "score": 0.9, "affect": { "valence": 9, "arousal": 9, "expression": {}, "features": [] } },
                { "bbox": [0, 0, 50, 50], "score": 0.8, "affect": {
                    "valence": 0.5, "arousal": -0.25,
                    "expression": { "anger": 0.1, "contempt": 0.1, "disgust": 0.1, "fear": 0.1, "happiness": 0.2, "neutral": 0.2, "sadness": 0.1, "surprise": 0.1 },
                    "features": feats, "crop": [50, 50] } },
            ],
        });
        let (v, summary) = affect_vector(&answer).unwrap().unwrap();
        assert_eq!(v.len(), 1290);
        assert_eq!(v[1279], 1279.0);
        assert_eq!(&v[1280..1282], &[0.5, -0.25]);
        assert_eq!(v[1280 + 2 + 4], 0.2, "happiness is fifth");
        assert_eq!(summary["face_index"], 1);
        assert!(summary["affect"].get("features").is_none(), "features are in the vector, not the summary");
        let every = summary["every_face"].as_array().unwrap();
        assert_eq!(every.len(), 2, "the other face is kept too");
        assert_eq!(every[0]["affect"]["valence"], 9);
        assert_eq!(every[1]["affect"]["arousal"], -0.25);
        assert!(every.iter().all(|f| f["affect"].get("features").is_none()), "no features in the reply file");

        let none = serde_json::json!({ "faces": [ { "bbox": [0, 0, 1, 1], "score": 0.9 } ] });
        assert!(affect_vector(&none).unwrap().is_none(), "a face too small to read");
        assert!(affect_vector(&serde_json::json!({ "faces": [] })).unwrap().is_none());
        assert!(affect_vector(&serde_json::json!({})).is_err());
    }
}
