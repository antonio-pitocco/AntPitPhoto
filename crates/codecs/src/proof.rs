//! Soft proofing against an output-device ICC profile (a printer/paper profile, RGB or CMYK, matrix
//! or LUT based): a 3D table that takes a colour in the pipeline's working space (linear Rec.2020)
//! through the device and back, so the loupe shows what the print can hold.
//!
//! - Forward with the chosen intent (perceptual or relative colorimetric), back with relative
//!   colorimetric: colours outside the device gamut come back mapped into it.
//! - **Simulate Paper & Ink**: absolute colorimetric rendering of the way back. The paper's white
//!   (the profile's media white point) replaces the screen's white, and the ink's black is the
//!   darkest the device tables give (no black-point compensation). The white is applied as a
//!   per-channel scale in linear Rec.2020 (a von Kries adaptation in RGB, close enough for the
//!   near-neutral whites of papers).
//! - Each entry carries a gamut flag: how far the relative-colorimetric round trip moved the colour.
//! - **Grey profiles** (a black-and-white printing profile, e.g. one made from a 21-step wedge with
//!   QTR-Create-ICC): the profile is read once as a curve, device value → luminance (through the
//!   CMS), and both the proof and the print conversion ([`PrintProfile`]) go through that same
//!   curve, so what the screen shows is what the converted file prints. Perceptual maps the image's
//!   black onto the paper's black (black point compensation, a linear scale of Y, as Adobe's BPC);
//!   relative colorimetric keeps the luminance and clips what the paper can't hold.
//!
//! Sources: ICC.1:2022 (rendering intents, media white point, absolute colorimetric scaling);
//! the transforms are moxcms's. Own design otherwise.

use lightcraft_color::{D50, D65, REC2020, bradford};
use moxcms::{ColorProfile, DataColorSpace, Layout, RenderingIntent, TransformOptions};

use crate::display::MAX_PROFILE_BYTES;

/// Rendering intent of the forward (image → device) conversion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProofIntent {
    #[default]
    Perceptual,
    Relative,
}

impl ProofIntent {
    pub fn parse(s: &str) -> Option<ProofIntent> {
        match s.to_ascii_lowercase().as_str() {
            "perceptual" => Some(ProofIntent::Perceptual),
            "relative" | "relativecolorimetric" => Some(ProofIntent::Relative),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ProofIntent::Perceptual => "perceptual",
            ProofIntent::Relative => "relative",
        }
    }
}

/// A proof table: `n³` entries over working-space RGB encoded with the sRGB curve (index
/// `(r * n + g) * n + b`), each the simulated linear Rec.2020 colour plus a gamut distance
/// (`[3]`, 0 = in gamut; colours whose round trip moved them more than ~0.02 are outside).
#[derive(Clone, Debug, PartialEq)]
pub struct ProofTable {
    pub n: usize,
    pub data: Vec<[f32; 4]>,
    pub description: Option<String>,
}

/// Grid size of [`ProofTable`]s.
pub const PROOF_GRID: usize = 33;

fn guarded<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok().flatten()
}

/// Build the proof table for an output profile. Errors say what's wrong with the file; nothing here
/// panics on a hostile profile.
pub fn proof_table(bytes: &[u8], intent: ProofIntent, paper_ink: bool) -> Result<ProofTable, String> {
    if bytes.len() > MAX_PROFILE_BYTES {
        return Err("the profile is too large".into());
    }
    let dev = guarded(|| ColorProfile::new_from_slice(bytes).ok()).ok_or("not a valid ICC profile")?;
    let (layout, ch) = match dev.color_space {
        DataColorSpace::Rgb => (Layout::Rgb, 3),
        DataColorSpace::Cmyk => (Layout::Rgba, 4),
        DataColorSpace::Gray => return gray_proof_table(bytes, &dev, intent, paper_ink),
        _ => return Err("only RGB, CMYK and grey output profiles can be proofed".into()),
    };
    let lin = crate::icc::linear_rec2020_profile();
    let opts = |i| TransformOptions { rendering_intent: i, ..TransformOptions::default() };
    let fwd_i = match intent {
        ProofIntent::Perceptual => RenderingIntent::Perceptual,
        ProofIntent::Relative => RenderingIntent::RelativeColorimetric,
    };
    let rel = RenderingIntent::RelativeColorimetric;
    let fwd = guarded(|| lin.create_transform_f32(Layout::Rgb, &dev, layout, opts(fwd_i)).ok()).ok_or("can't convert to this profile")?;
    let fwd_rel = guarded(|| lin.create_transform_f32(Layout::Rgb, &dev, layout, opts(rel)).ok()).ok_or("can't convert to this profile")?;
    let back = guarded(|| dev.create_transform_f32(layout, &lin, Layout::Rgb, opts(rel)).ok()).ok_or("can't convert from this profile")?;

    let n = PROOF_GRID;
    let grid: Vec<f32> = (0..n * n * n)
        .flat_map(|i| [i / (n * n), (i / n) % n, i % n].map(|k| lightcraft_color::transfer::srgb_to_linear(k as f32 / (n - 1) as f32)))
        .collect();
    let round_trip = |there: &dyn moxcms::TransformExecutor<f32>| -> Option<Vec<f32>> {
        let mut device = vec![0f32; n * n * n * ch];
        there.transform(&grid, &mut device).ok()?;
        let mut out = vec![0f32; n * n * n * 3];
        back.transform(&device, &mut out).ok()?;
        Some(out)
    };
    let sim = guarded(|| round_trip(fwd.as_ref())).ok_or("the profile's tables can't be applied")?;
    let colorimetric = guarded(|| round_trip(fwd_rel.as_ref())).ok_or("the profile's tables can't be applied")?;
    let paper = if paper_ink { paper_white(&dev) } else { [1.0; 3] };
    let enc = |v: f32| lightcraft_color::transfer::linear_to_srgb(v.clamp(0.0, 1.0));
    let data = (0..n * n * n)
        .map(|i| {
            let c = |v: &[f32], k: usize| v.get(i * 3 + k).copied().filter(|x| x.is_finite()).unwrap_or(0.0);
            let dist = (0..3).map(|k| (enc(c(&colorimetric, k)) - enc(c(&grid, k))).abs()).fold(0.0f32, f32::max);
            [c(&sim, 0) * paper[0], c(&sim, 1) * paper[1], c(&sim, 2) * paper[2], dist]
        })
        .collect();
    let description = crate::icc::parse(bytes).and_then(|i| i.description);
    Ok(ProofTable { n, data, description })
}

/// Luminance weights of linear Rec.2020 (the proof's working space).
const REC2020_LUMA: [f32; 3] = [0.2627, 0.6780, 0.0593];

/// Samples of a [`GrayCurve`].
const GRAY_STEPS: usize = 4096;

/// A grey output profile as a curve: device value (0..1, evenly sampled) → luminance relative to
/// the paper white, as the CMS reads the profile (relative colorimetric). Made monotonic, so it
/// inverts; a profile whose device 0 is white (an "ink" encoding) is handled too.
#[derive(Clone, Debug)]
struct GrayCurve {
    y: Vec<f32>,
    /// `y` grows with the device value (0 = black).
    rising: bool,
    /// Black point compensation: Y → `black + Y × (white − black)` before inverting.
    bpc: bool,
}

impl GrayCurve {
    fn new(dev: &ColorProfile, intent: ProofIntent) -> Result<GrayCurve, String> {
        let lin = crate::icc::linear_rec2020_profile();
        let opts = TransformOptions { rendering_intent: RenderingIntent::RelativeColorimetric, ..TransformOptions::default() };
        let t = guarded(|| dev.create_transform_f32(Layout::Gray, &lin, Layout::Rgb, opts).ok()).ok_or("can't read this grey profile")?;
        let src: Vec<f32> = (0..GRAY_STEPS).map(|i| i as f32 / (GRAY_STEPS - 1) as f32).collect();
        let mut out = vec![0f32; GRAY_STEPS * 3];
        guarded(|| t.transform(&src, &mut out).ok()).ok_or("the grey profile's curve can't be applied")?;
        let mut y: Vec<f32> = out.as_chunks::<3>().0.iter().map(|c| (0..3).map(|k| REC2020_LUMA[k] * c[k]).sum::<f32>()).collect();
        if y.len() != GRAY_STEPS || !y.iter().all(|v| v.is_finite()) {
            return Err("the grey profile's curve gives no usable values".into());
        }
        let rising = y.last().copied().unwrap_or(0.0) >= y.first().copied().unwrap_or(0.0);
        // monotonic: a measured curve may wobble by a hair
        if rising {
            let mut m = f32::MIN;
            y.iter_mut().for_each(|v| {
                m = m.max(*v);
                *v = m;
            });
        } else {
            let mut m = f32::MAX;
            y.iter_mut().for_each(|v| {
                m = m.min(*v);
                *v = m;
            });
        }
        let (black, white) = Self::ends(&y, rising);
        if white - black <= 0.05 {
            return Err("the grey profile has no tonal range (its black and white are the same)".into());
        }
        Ok(GrayCurve { y, rising, bpc: intent == ProofIntent::Perceptual })
    }

    fn ends(y: &[f32], rising: bool) -> (f32, f32) {
        let (a, b) = (y.first().copied().unwrap_or(0.0), y.last().copied().unwrap_or(1.0));
        if rising { (a, b) } else { (b, a) }
    }

    /// The paper's black and white (relative luminance).
    fn black_white(&self) -> (f32, f32) {
        Self::ends(&self.y, self.rising)
    }

    /// Luminance the device value `d` (0..1) prints.
    fn print(&self, d: f32) -> f32 {
        let f = d.clamp(0.0, 1.0) * (GRAY_STEPS - 1) as f32;
        let i = (f as usize).min(GRAY_STEPS - 2);
        let t = f - i as f32;
        let (a, b) = (self.y.get(i).copied().unwrap_or(0.0), self.y.get(i + 1).copied().unwrap_or(0.0));
        a + (b - a) * t
    }

    /// The device value (0..1) that prints the image luminance `y` (relative, 0..1): through black
    /// point compensation for perceptual, clipped to what the paper holds.
    fn device(&self, y: f32) -> f32 {
        let (black, white) = self.black_white();
        let y = if y.is_finite() { y.clamp(0.0, 1.0) } else { 0.0 };
        let target = if self.bpc { black + y * (white - black) } else { y }.clamp(black, white);
        // binary search for the step holding `target` (the curve is monotonic)
        let key = |v: f32| if self.rising { v } else { -v };
        let k = key(target);
        let i = self.y.partition_point(|v| key(*v) < k).clamp(1, GRAY_STEPS - 1);
        let (a, b) = (self.y.get(i - 1).copied().unwrap_or(0.0), self.y.get(i).copied().unwrap_or(0.0));
        let t = if (b - a).abs() > 1e-9 { ((target - a) / (b - a)).clamp(0.0, 1.0) } else { 0.0 };
        ((i - 1) as f32 + t) / (GRAY_STEPS - 1) as f32
    }
}

/// The proof table of a grey output profile (see [`GrayCurve`]).
fn gray_proof_table(bytes: &[u8], dev: &ColorProfile, intent: ProofIntent, paper_ink: bool) -> Result<ProofTable, String> {
    let curve = GrayCurve::new(dev, intent)?;
    let relative = GrayCurve { bpc: false, ..curve.clone() };
    let paper = if paper_ink { paper_white(dev) } else { [1.0; 3] };
    let enc = |v: f32| lightcraft_color::transfer::linear_to_srgb(v.clamp(0.0, 1.0));
    let n = PROOF_GRID;
    let data = (0..n * n * n)
        .map(|i| {
            let c = [i / (n * n), (i / n) % n, i % n].map(|k| lightcraft_color::transfer::srgb_to_linear(k as f32 / (n - 1) as f32));
            let y = (0..3).map(|k| REC2020_LUMA[k] * c[k]).sum::<f32>();
            let printed = curve.print(curve.device(y));
            // out of gamut: any colour (the paper prints grey), and tones the paper can't hold
            let held = relative.print(relative.device(y));
            let dist = (0..3).map(|k| (enc(held) - enc(c[k])).abs()).fold(0.0f32, f32::max);
            [printed * paper[0], printed * paper[1], printed * paper[2], dist]
        })
        .collect();
    let description = crate::icc::parse(bytes).and_then(|i| i.description);
    Ok(ProofTable { n, data, description })
}

/// An output-device profile (a printer with a paper) to convert prints into, checked and parsed
/// once. RGB: [`PrintProfile::convert8`] / [`PrintProfile::convert16`] take an image's samples
/// from a named working space into the device's RGB, as the printer driver expects them with its
/// own colour management off. Grey (a black-and-white printing profile, [`PrintProfile::is_gray`]):
/// [`PrintProfile::gray8`] / [`PrintProfile::gray16`] make the one-channel file, through the same
/// curve as the proof. CMYK profiles are refused (the drivers of photo printers take RGB).
pub struct PrintProfile {
    dev: ColorProfile,
    intent: RenderingIntent,
    gray: Option<GrayCurve>,
    /// The profile's bytes, embedded in the converted file.
    pub bytes: Vec<u8>,
    /// The profile's description, when it has one.
    pub description: Option<String>,
}

impl PrintProfile {
    pub fn new(bytes: &[u8], intent: ProofIntent) -> Result<PrintProfile, String> {
        if bytes.len() > MAX_PROFILE_BYTES {
            return Err("the profile is too large".into());
        }
        let dev = guarded(|| ColorProfile::new_from_slice(bytes).ok()).ok_or("not a valid ICC profile")?;
        let gray = match dev.color_space {
            DataColorSpace::Rgb => None,
            DataColorSpace::Gray => Some(GrayCurve::new(&dev, intent)?),
            _ => return Err("only RGB and grey printer profiles can be printed to (CMYK is the printer driver's job)".into()),
        };
        let rendering = match intent {
            ProofIntent::Perceptual => RenderingIntent::Perceptual,
            ProofIntent::Relative => RenderingIntent::RelativeColorimetric,
        };
        Ok(PrintProfile { dev, intent: rendering, gray, bytes: bytes.to_vec(), description: crate::icc::parse(bytes).and_then(|i| i.description) })
    }

    /// A grey (black-and-white) printing profile: the file is written with one channel, through
    /// [`PrintProfile::gray8`] / [`PrintProfile::gray16`].
    pub fn is_gray(&self) -> bool {
        self.gray.is_some()
    }

    /// Relative luminance of each encoded value of `src` (`levels` steps).
    fn luminance_table(src: crate::space::NamedSpace, levels: usize) -> ([f32; 3], Vec<f32>) {
        let w = src.to_xyz_d50().0[1].map(|v| v as f32);
        let trc = src.trc();
        let max = (levels - 1) as f32;
        (w, (0..levels).map(|i| trc.to_linear(i as f32 / max)).collect())
    }

    /// One grey sample per pixel of interleaved 8-bit RGBA encoded in `src` (alpha dropped).
    pub fn gray8(&self, src: crate::space::NamedSpace, rgba: &[u8]) -> Result<Vec<u8>, String> {
        let curve = self.gray.as_ref().ok_or("not a grey printer profile")?;
        let (w, lin) = Self::luminance_table(src, 256);
        let at = |v: u8| lin.get(v as usize).copied().unwrap_or(0.0);
        Ok(rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| {
                let y = w[0] * at(p[0]) + w[1] * at(p[1]) + w[2] * at(p[2]);
                (curve.device(y) * 255.0).round().clamp(0.0, 255.0) as u8
            })
            .collect())
    }

    /// One grey sample per pixel of interleaved 16-bit RGB encoded in `src`.
    pub fn gray16(&self, src: crate::space::NamedSpace, rgb: &[u16]) -> Result<Vec<u16>, String> {
        let curve = self.gray.as_ref().ok_or("not a grey printer profile")?;
        let (w, lin) = Self::luminance_table(src, 65536);
        let at = |v: u16| lin.get(v as usize).copied().unwrap_or(0.0);
        Ok(rgb
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| {
                let y = w[0] * at(p[0]) + w[1] * at(p[1]) + w[2] * at(p[2]);
                (curve.device(y) * 65535.0).round().clamp(0.0, 65535.0) as u16
            })
            .collect())
    }

    fn source(src: crate::space::NamedSpace) -> Result<ColorProfile, String> {
        guarded(|| ColorProfile::new_from_slice(&crate::icc::write_named(src)).ok()).ok_or_else(|| "can't read the working profile".to_string())
    }

    fn options(&self) -> TransformOptions {
        TransformOptions { rendering_intent: self.intent, ..TransformOptions::default() }
    }

    /// Convert interleaved 8-bit RGBA samples (alpha kept) encoded in `src` to the device (RGB
    /// profiles; a grey one goes through [`PrintProfile::gray8`]).
    pub fn convert8(&self, src: crate::space::NamedSpace, rgba: &mut [u8]) -> Result<(), String> {
        if self.is_gray() {
            return Err("a grey printer profile writes one channel (gray8)".into());
        }
        let from = Self::source(src)?;
        let t = guarded(|| from.create_transform_8bit(Layout::Rgba, &self.dev, Layout::Rgba, self.options()).ok())
            .ok_or("can't convert to this printer profile")?;
        let input = rgba.to_vec();
        guarded(|| t.transform(&input, rgba).ok()).ok_or_else(|| "the printer profile's tables can't be applied".to_string())
    }

    /// Convert interleaved 16-bit RGB samples encoded in `src` to the device (RGB profiles; a grey
    /// one goes through [`PrintProfile::gray16`]).
    pub fn convert16(&self, src: crate::space::NamedSpace, rgb: &mut [u16]) -> Result<(), String> {
        if self.is_gray() {
            return Err("a grey printer profile writes one channel (gray16)".into());
        }
        let from = Self::source(src)?;
        let t = guarded(|| from.create_transform_16bit(Layout::Rgb, &self.dev, Layout::Rgb, self.options()).ok())
            .ok_or("can't convert to this printer profile")?;
        let input = rgb.to_vec();
        guarded(|| t.transform(&input, rgb).ok()).ok_or_else(|| "the printer profile's tables can't be applied".to_string())
    }
}

/// The paper's white in linear Rec.2020 (screen white = (1, 1, 1)), from the media white point.
fn paper_white(p: &ColorProfile) -> [f32; 3] {
    let Some(w) = p.media_white_point else { return [1.0; 3] };
    let to_xyz = bradford(D65, D50).mul(&REC2020.to_xyz());
    let Some(from_xyz) = to_xyz.inverse() else { return [1.0; 3] };
    // the PCS white is D50 = Rec.2020 (1, 1, 1) after adaptation; the paper is relative to it
    let d50 = to_xyz.apply([1.0; 3]);
    let s = [w.x / d50[0], w.y / d50[1], w.z / d50[2]];
    let rgb = from_xyz.apply([d50[0] * s[0], d50[1] * s[1], d50[2] * s[2]]);
    if rgb.iter().all(|v| v.is_finite() && *v > 0.05 && *v <= 1.5) { rgb.map(|v| (v as f32).min(1.0)) } else { [1.0; 3] }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::NamedSpace;

    fn at(t: &ProofTable, rgb: [usize; 3]) -> [f32; 4] {
        t.data[(rgb[0] * t.n + rgb[1]) * t.n + rgb[2]]
    }

    #[test]
    fn srgb_proof_flags_wide_colours_and_keeps_grey() {
        let t = proof_table(&crate::icc::write_named(NamedSpace::Srgb), ProofIntent::Relative, false).unwrap();
        let top = t.n - 1;
        // Rec.2020 pure green is far outside sRGB; mid grey and white are inside and unchanged
        assert!(at(&t, [0, top, 0])[3] > 0.05, "{:?}", at(&t, [0, top, 0]));
        let g = at(&t, [16, 16, 16]);
        assert!(g[3] < 0.01, "{g:?}");
        let lin = lightcraft_color::transfer::srgb_to_linear(16.0 / 32.0);
        assert!((0..3).all(|k| (g[k] - lin).abs() < 0.01), "{g:?} vs {lin}");
        let w = at(&t, [top; 3]);
        assert!((0..3).all(|k| (w[k] - 1.0).abs() < 0.01), "{w:?}");
    }

    #[test]
    fn paper_white_dims_and_tints_white() {
        let mut p = ColorProfile::new_from_slice(&crate::icc::write_named(NamedSpace::AdobeRgb)).unwrap();
        // a warm, slightly dull paper
        p.media_white_point = Some(moxcms::Xyzd { x: 0.9642 * 0.92, y: 0.90, z: 0.8249 * 0.80 });
        let bytes = p.encode().unwrap();
        let top = PROOF_GRID - 1;
        let plain = proof_table(&bytes, ProofIntent::Perceptual, false).unwrap();
        let paper = proof_table(&bytes, ProofIntent::Perceptual, true).unwrap();
        let (w0, w1) = (at(&plain, [top; 3]), at(&paper, [top; 3]));
        assert!((0..3).all(|k| (w0[k] - 1.0).abs() < 0.01), "{w0:?}");
        assert!(w1[1] < 0.95 && w1[2] < w1[0], "paper white is dimmer and warmer: {w1:?}");
    }

    #[test]
    fn prints_convert_into_the_printer_space() {
        // an "Adobe RGB printer": sRGB red becomes Adobe RGB's (less saturated code values)
        let p = PrintProfile::new(&crate::icc::write_named(NamedSpace::AdobeRgb), ProofIntent::Relative).unwrap();
        let mut px = [255u8, 0, 0, 255, 128, 128, 128, 255];
        p.convert8(NamedSpace::Srgb, &mut px).unwrap();
        assert!(px[0] < 240 && px[1] < 40 && px[3] == 255, "{px:?}");
        assert!(px[4].abs_diff(128) <= 2 && px[4] == px[5] && px[5] == px[6], "grey stays grey: {px:?}");
        let mut deep = [65535u16, 0, 0];
        p.convert16(NamedSpace::Srgb, &mut deep).unwrap();
        assert!(deep[0] < 62000, "{deep:?}");
        // the same space is (nearly) the identity
        let same = PrintProfile::new(&crate::icc::write_named(NamedSpace::Srgb), ProofIntent::Relative).unwrap();
        let mut q = [200u8, 100, 50, 255];
        same.convert8(NamedSpace::Srgb, &mut q).unwrap();
        assert!(q[0].abs_diff(200) <= 1 && q[1].abs_diff(100) <= 1 && q[2].abs_diff(50) <= 1, "{q:?}");
        assert!(PrintProfile::new(b"nope", ProofIntent::Perceptual).is_err());
    }

    /// A QTR-like grey printing profile: a measured-looking curve (dot gain in the shadows, the
    /// paper's black at L* ≈ 11), a slightly warm, dim paper white.
    pub(crate) fn qtr_like_gray() -> Vec<u8> {
        let mut p = ColorProfile::new_gray_with_gamma(2.2);
        let ymin = 0.0125f32;
        let lut: Vec<u16> = (0..256)
            .map(|i| {
                let d = i as f32 / 255.0;
                let y = ymin + (1.0 - ymin) * d.powf(2.2) * (1.0 + 0.25 * (1.0 - d) * d);
                (y.clamp(0.0, 1.0) * 65535.0).round() as u16
            })
            .collect();
        p.gray_trc = Some(moxcms::ToneReprCurve::Lut(lut));
        p.media_white_point = Some(moxcms::Xyzd { x: 0.9642 * 0.95, y: 0.94, z: 0.8249 * 0.88 });
        p.encode().unwrap()
    }

    #[test]
    fn antpitlab_grey_profiles_print_one_channel_through_the_proof_curve() {
        let bytes = qtr_like_gray();
        let p = PrintProfile::new(&bytes, ProofIntent::Perceptual).unwrap();
        assert!(p.is_gray());
        assert!(p.convert8(NamedSpace::Srgb, &mut [0, 0, 0, 255]).is_err(), "grey is one channel");
        // white is paper, black is the paper's black (black point compensation), the rest monotonic
        let g = p.gray16(NamedSpace::AdobeRgb, &[0, 0, 0, 65535, 65535, 65535, 30000, 30000, 30000, 31000, 31000, 31000]).unwrap();
        assert_eq!(g.len(), 4);
        assert!(g[0] < 40 && g[1] > 65500, "{g:?}");
        assert!(g[2] < g[3], "{g:?}");
        // relative colorimetric clips what the paper can't hold: the deep shadows all go to 0
        let r = PrintProfile::new(&bytes, ProofIntent::Relative).unwrap();
        let deep = r.gray8(NamedSpace::Srgb, &[3, 3, 3, 255, 8, 8, 8, 255, 40, 40, 40, 255]).unwrap();
        assert_eq!(&deep[..2], &[0, 0]);
        assert!(deep[2] > 0);
        // a colour prints its luminance: sRGB green is lighter than sRGB blue
        let c = p.gray8(NamedSpace::Srgb, &[0, 255, 0, 255, 0, 0, 255, 255]).unwrap();
        assert!(c[0] > c[1] + 100, "{c:?}");
        // the proof sees the same paper: every colour is out of the grey gamut, a grey is in
        let t = proof_table(&bytes, ProofIntent::Perceptual, false).unwrap();
        let top = t.n - 1;
        assert!(at(&t, [top, 0, 0])[3] > 0.05);
        assert!(at(&t, [16, 16, 16])[3] < 0.01, "{:?}", at(&t, [16, 16, 16]));
        // its black is the paper's (not the screen's), its white the screen's without paper simulation
        let b = at(&t, [0; 3]);
        assert!((b[0] - 0.0125).abs() < 0.002 && b[0] == b[1] && b[1] == b[2], "{b:?}");
        assert!((at(&t, [top; 3])[1] - 1.0).abs() < 0.005);
        let paper = proof_table(&bytes, ProofIntent::Perceptual, true).unwrap();
        assert!(at(&paper, [top; 3])[1] < 0.97);
    }

    /// The acceptance of the grey print: on a 21-step wedge, the soft proof (the table, sampled
    /// trilinearly as the loupe does) and the converted 16-bit file read back through the profile
    /// (the print) agree within ΔL* 2, for both intents.
    #[test]
    fn antpitlab_grey_proof_matches_the_print_on_21_steps() {
        let bytes = qtr_like_gray();
        let dev = ColorProfile::new_from_slice(&bytes).unwrap();
        let lin = crate::icc::linear_rec2020_profile();
        let opts = TransformOptions { rendering_intent: RenderingIntent::RelativeColorimetric, ..TransformOptions::default() };
        let read_back = dev.create_transform_f32(Layout::Gray, &lin, Layout::Rgb, opts).unwrap();
        let lstar = |y: f32| {
            let y = y.max(0.0) as f64;
            if y > 216.0 / 24389.0 { 116.0 * y.cbrt() - 16.0 } else { y * 24389.0 / 27.0 }
        };
        let sample = |t: &ProofTable, rgb: [f32; 3]| -> f32 {
            let m = (t.n - 1) as f32;
            let f = rgb.map(|v| lightcraft_color::transfer::linear_to_srgb(v.clamp(0.0, 1.0)) * m);
            let i0 = f.map(|v| (v.floor() as usize).min(t.n - 2));
            let w = [f[0] - i0[0] as f32, f[1] - i0[1] as f32, f[2] - i0[2] as f32];
            (0..8usize)
                .map(|c| {
                    let b = [c >> 2 & 1, c >> 1 & 1, c & 1];
                    let k: f32 = (0..3).map(|j| if b[j] == 1 { w[j] } else { 1.0 - w[j] }).product();
                    k * t.data[((i0[0] + b[0]) * t.n + i0[1] + b[1]) * t.n + i0[2] + b[2]][1]
                })
                .sum()
        };
        for intent in [ProofIntent::Perceptual, ProofIntent::Relative] {
            let table = proof_table(&bytes, intent, false).unwrap();
            let p = PrintProfile::new(&bytes, intent).unwrap();
            // the wedge: 21 steps evenly spaced in L*, as an Adobe RGB 16-bit grey file
            let trc = NamedSpace::AdobeRgb.trc();
            let mut worst = 0.0f64;
            for step in 0..21 {
                let l = 100.0 * step as f64 / 20.0;
                let y = if l > 8.0 { ((l + 16.0) / 116.0).powi(3) } else { l * 27.0 / 24389.0 } as f32;
                let v = (trc.from_linear(y) * 65535.0).round() as u16;
                let device = p.gray16(NamedSpace::AdobeRgb, &[v, v, v]).unwrap()[0];
                let mut printed = [0f32; 3];
                read_back.transform(&[device as f32 / 65535.0], &mut printed).unwrap();
                let proofed = sample(&table, [y; 3]);
                let d = (lstar(printed[1]) - lstar(proofed)).abs();
                worst = worst.max(d);
                assert!(d <= 2.0, "{intent:?} step {step}: print L* {:.2} vs proof L* {:.2}", lstar(printed[1]), lstar(proofed));
            }
            assert!(worst < 2.0, "{intent:?}: {worst}");
        }
    }

    #[test]
    fn antpitlab_flat_or_broken_grey_profiles_are_errors() {
        let mut flat = ColorProfile::new_gray_with_gamma(2.2);
        flat.gray_trc = Some(moxcms::ToneReprCurve::Lut(vec![30000, 30000]));
        let flat = flat.encode().unwrap();
        assert!(PrintProfile::new(&flat, ProofIntent::Perceptual).is_err());
        assert!(proof_table(&flat, ProofIntent::Perceptual, false).is_err());
        let good = qtr_like_gray();
        for i in (0..good.len()).step_by(7) {
            let mut b = good.clone();
            b[i] ^= 0x5a;
            let _ = PrintProfile::new(&b, ProofIntent::Perceptual).map(|p| p.gray8(NamedSpace::Srgb, &[1, 2, 3, 255]));
            let _ = proof_table(&b, ProofIntent::Relative, true);
        }
    }

    #[test]
    fn hostile_profiles_are_errors() {
        assert!(proof_table(&[], ProofIntent::Perceptual, false).is_err());
        assert!(proof_table(&[0u8; 400], ProofIntent::Relative, true).is_err());
        let good = crate::icc::write_named(NamedSpace::DisplayP3);
        for i in (0..good.len()).step_by(11) {
            let mut b = good.clone();
            b[i] ^= 0x5a;
            let _ = proof_table(&b, ProofIntent::Perceptual, true);
        }
    }
}
