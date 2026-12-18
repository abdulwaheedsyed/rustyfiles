//! DirectLook's pictures on Linux (`look::decode`): the image crate's decoders (the formats `thumbnails` reads), the picture turned
//! the way its EXIF says, and every frame of an animated GIF, PNG or WebP. The decode was a stand-in that always failed, so DirectLook
//! only ever had the list's 256 px thumbnail, drawn stretched to the window, and an animation stood still.
//!
//! `animated`, `frames_of` and their bounds are rf-win's (`look/decode.rs`), which is Windows-only. Not here: the EXIF fields list
//! (rf-win reads it with kamadak-exif, not a dependency of this crate), RAW files and SVG. A design file shows the picture saved
//! inside it, read by `crate::design` (rf-win's own source) and enlarged the way rf-win's decode does it.

use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, anyhow};
use image::{AnimationDecoder, DynamicImage, ImageDecoder};

use crate::platform::look::decode::{Decoded, DecodedSource};
use crate::thumbnails::{fit, to_bgra};
use crate::thumbs::Bgra;

/// The most frames of one animation that are kept, and the most bytes all its kept frames may take together.
///
/// WHY (rf-win, a private security report, 2026-12-15). Every frame was decoded and kept, whatever their number: a frame costs a few
/// bytes in the file and up to `max_side` squared times four in memory, so a small file could ask for more memory than there is, and a
/// refused allocation ends the whole program. An animation longer than this plays as far as it was read.
const MAX_FRAMES: usize = 4096;
const MAX_FRAME_BYTES: usize = 768 << 20;

/// What a decoder of ours may allocate for one picture: the image crate's own default (512 MB), said out loud because the decoders
/// made directly (`animated`) start with no limit at all.
fn decode_limits() -> image::Limits {
    image::Limits::default()
}

fn frames_of(frames: image::Frames<'_>, max_side: u32) -> anyhow::Result<Vec<(Bgra, u32)>> {
    let mut out = Vec::new();
    let mut kept = 0usize;
    for f in frames {
        let f = f?;
        let (n, d) = f.delay().numer_denom_ms();
        let ms = if d == 0 { 100 } else { (n / d).max(20) };
        let frame = to_bgra(&fit(f.into_buffer(), max_side));
        kept = kept.saturating_add(frame.data.len());
        out.push((frame, ms));
        if out.len() >= MAX_FRAMES || kept >= MAX_FRAME_BYTES {
            break;
        }
    }
    Ok(out)
}

/// An animated GIF, PNG (APNG) or WebP: its frames when it has more than one.
fn animated(bytes: &[u8], format: image::ImageFormat, max_side: u32) -> Option<Vec<(Bgra, u32)>> {
    use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
    let frames = match format {
        image::ImageFormat::Gif => {
            let mut d = GifDecoder::new(Cursor::new(bytes)).ok()?;
            d.set_limits(decode_limits()).ok()?;
            frames_of(d.into_frames(), max_side).ok()?
        }
        image::ImageFormat::Png => {
            let d = PngDecoder::with_limits(Cursor::new(bytes), decode_limits()).ok()?;
            if !d.is_apng().ok()? {
                return None;
            }
            frames_of(d.apng().ok()?.into_frames(), max_side).ok()?
        }
        image::ImageFormat::WebP => {
            let mut d = WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !d.has_animation() {
                return None;
            }
            d.set_limits(decode_limits()).ok()?;
            frames_of(d.into_frames(), max_side).ok()?
        }
        _ => return None,
    };
    (frames.len() > 1).then_some(frames)
}

/// A design file's own picture is small (CorelDRAW saves 256 px on the short side): it is shown enlarged smoothly to at least this
/// long side, as on Windows.
const DESIGN_SIDE: u32 = 720;

/// The size a design file's picture is shown at: enlarged to `DESIGN_SIDE`, within `max_side` (rf-win's `design_size`).
fn design_size(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let long = w.max(h).max(1);
    let target = DESIGN_SIDE.max(long).min(max_side);
    let s = target as f64 / long as f64;
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

/// The picture saved inside a design file (CorelDRAW, EPS, Krita and the others), or `None` when it has none.
fn design(path: &Path, max_side: u32) -> Option<Decoded> {
    let img = crate::design::preview(path)?;
    let (w, h) = img.dimensions();
    let (dw, dh) = design_size(w, h, max_side);
    let img = if (dw, dh) == (w, h) { img } else { image::imageops::resize(&img, dw, dh, image::imageops::FilterType::CatmullRom) };
    Some(Decoded { source: DecodedSource::Image, frames: vec![(to_bgra(&img), 0)], orientation: 1, exif: Vec::new(), width: dw, height: dh })
}

/// The picture at `path`, its longer side at most `max_side`, turned upright; `width` and `height` are its whole size once turned
/// (an animation's are its frames', as on Windows).
pub fn decode(path: &Path, max_side: u32) -> anyhow::Result<Decoded> {
    // (before reading the file: a CorelDRAW file is tens of MB, its picture one small entry)
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if crate::design::is_design_ext(&ext) {
        if let Some(d) = design(path, max_side) {
            return Ok(d);
        }
    }
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    let mut reader = image::ImageReader::new(Cursor::new(&bytes[..])).with_guessed_format()?;
    reader.limits(decode_limits());
    let format = reader.format().ok_or_else(|| anyhow!("unknown format"))?;
    if let Some(frames) = animated(&bytes, format, max_side) {
        let (width, height) = (frames[0].0.width, frames[0].0.height);
        return Ok(Decoded { source: DecodedSource::Image, frames, orientation: 1, exif: Vec::new(), width, height });
    }
    let mut dec = reader.into_decoder()?;
    let orientation = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(orientation);
    let (width, height) = (img.width(), img.height());
    let frame = to_bgra(&fit(img.into_rgba8(), max_side));
    Ok(Decoded { source: DecodedSource::Image, frames: vec![(frame, 0)], orientation: orientation.to_exif(), exif: Vec::new(), width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rf-linux-decode-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A picture bigger than asked for comes smaller, in BGRA, with its whole size given.
    #[test]
    fn a_big_picture_is_shrunk_and_keeps_its_size() {
        let d = scratch("png");
        let p = d.join("wide.png");
        image::RgbaImage::from_pixel(400, 200, image::Rgba([255, 0, 0, 255])).save(&p).unwrap();
        let got = decode(&p, 100).unwrap();
        assert_eq!((got.width, got.height), (400, 200));
        assert_eq!(got.frames.len(), 1);
        let (frame, _) = &got.frames[0];
        assert_eq!((frame.width, frame.height), (100, 50));
        assert_eq!(&frame.data[..4], &[0, 0, 255, 255], "red, in BGRA");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A Krita file shows the picture saved inside it, enlarged to 720 px on its long side, or to the size asked for if smaller.
    #[test]
    fn a_design_file_shows_its_saved_picture() {
        let d = scratch("design");
        let p = d.join("art.kra");
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(40, 30, image::Rgba([255, 0, 0, 255])))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(&p).unwrap());
        z.start_file("mergedimage.png", zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut z, &png).unwrap();
        z.finish().unwrap();
        let got = decode(&p, 4096).unwrap();
        assert_eq!((got.width, got.height), (720, 540));
        assert_eq!(got.frames.len(), 1);
        assert_eq!(&got.frames[0].0.data[..4], &[0, 0, 255, 255], "red, in BGRA");
        let small = decode(&p, 100).unwrap();
        assert_eq!((small.width, small.height), (100, 75));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A photo the camera saved on its side (EXIF orientation 6) is turned upright, and its size is the turned one.
    #[test]
    fn a_photo_is_turned_the_way_its_exif_says() {
        let d = scratch("jpeg");
        let p = d.join("side.jpg");
        let mut jpeg = Vec::new();
        image::RgbImage::from_pixel(40, 20, image::Rgb([0, 128, 255])).write_to(&mut Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        // an APP1 EXIF block right after the start marker: one entry, Orientation (0x0112) = 6
        let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        jpeg.splice(2..2, app1);
        std::fs::write(&p, &jpeg).unwrap();
        let got = decode(&p, 8192).unwrap();
        assert_eq!(got.orientation, 6);
        assert_eq!((got.width, got.height), (20, 40));
        assert_eq!((got.frames[0].0.width, got.frames[0].0.height), (20, 40));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An animated GIF gives its frames, each with its delay.
    #[test]
    fn an_animation_gives_its_frames() {
        use image::codecs::gif::GifEncoder;
        let d = scratch("gif");
        let p = d.join("blink.gif");
        let frame = |c: u8| image::Frame::from_parts(image::RgbaImage::from_pixel(4, 4, image::Rgba([c, c, c, 255])), 0, 0, image::Delay::from_numer_denom_ms(50, 1));
        {
            let mut enc = GifEncoder::new(std::fs::File::create(&p).unwrap());
            enc.encode_frames([frame(0), frame(255)]).unwrap();
        }
        let got = decode(&p, 8192).unwrap();
        assert_eq!(got.frames.len(), 2);
        assert!(got.frames.iter().all(|(_, ms)| *ms == 50));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// DirectLook asks through `look::decode`: both of its ways in read the picture (they were a stand-in that always failed).
    #[test]
    fn directlook_reads_pictures_through_look_decode() {
        let d = scratch("look");
        let p = d.join("square.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([0, 255, 0, 255])).save(&p).unwrap();
        let full = crate::platform::look::decode::decode_full(&p, 32).unwrap();
        assert_eq!((full.width, full.height, full.frames[0].0.width), (64, 64, 32));
        assert!(crate::platform::look::decode::decode_picture(&p, 32).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file that is no picture is an error, not a panic.
    #[test]
    fn a_file_that_is_no_picture_is_an_error() {
        let d = scratch("text");
        let p = d.join("notes.png");
        std::fs::write(&p, b"just some words").unwrap();
        assert!(decode(&p, 8192).is_err());
        assert!(decode(&d.join("missing.png"), 8192).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
