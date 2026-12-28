//! Received Lottie stickers as animated WebP, for a reader that draws only that.

use std::path::{Path, PathBuf};

/// More than the decoder gives of any sticker.
const FRAMES: usize = 320;

/// The animated WebP of the sticker at `path`, kept in `out` under its
/// content's hash and made once. `None` for a file outside `media`, and for
/// one that cannot be drawn.
pub(super) fn convert(path: &Path, media: &Path, out: &Path) -> Option<PathBuf> {
    let source = path.canonicalize().ok()?;
    if !source.starts_with(media.canonicalize().ok()?) {
        return None;
    }
    let hash = crate::backend::sticker_store::content_hash(&std::fs::read(&source).ok()?);
    let target = out.join(format!("{hash}.webp"));
    if target.is_file() {
        return Some(target);
    }
    let frames = crate::lottie::decode(&source, FRAMES)?
        .iter()
        .map(|(frame, delay)| {
            let millis = u32::try_from(delay.as_millis()).unwrap_or(u32::MAX);
            Some((straight(frame)?, millis.max(10)))
        })
        .collect::<Option<Vec<_>>>()?;
    let webp = crate::backend::sticker_import::encode_animated(frames)?;
    std::fs::create_dir_all(out).ok()?;
    // Whole or not there: a reader may look at any time.
    let staged = tempfile::NamedTempFile::new_in(out).ok()?;
    std::fs::write(staged.path(), webp).ok()?;
    if staged.persist(&target).is_err() && !target.is_file() {
        return None;
    }
    Some(target)
}

/// The drawer's pixels are multiplied by their alpha; WebP's are not.
fn straight(frame: &egui::ColorImage) -> Option<image::RgbaImage> {
    let [width, height] = frame.size;
    let pixels = frame
        .pixels
        .iter()
        .flat_map(egui::Color32::to_srgba_unmultiplied)
        .collect();
    image::RgbaImage::from_raw(width as u32, height as u32, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A square on its way from one corner to the other: frames that are all
    /// alike would make a still picture.
    const JSON: &str = r#"{"v":"5.7.6","fr":30,"ip":0,"op":30,"w":64,"h":64,"layers":[
        {"ty":4,"ind":1,"ip":0,"op":30,"st":0,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},
        "p":{"a":1,"k":[{"t":0,"s":[10,10,0],"i":{"x":[1],"y":[1]},"o":{"x":[0],"y":[0]}},
        {"t":30,"s":[50,50,0]}]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},
        "shapes":[{"ty":"gr","it":[{"ty":"rc","d":1,"p":{"a":0,"k":[0,0]},"s":{"a":0,"k":[20,20]},
        "r":{"a":0,"k":0}},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100},"r":1},
        {"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},
        "r":{"a":0,"k":0},"o":{"a":0,"k":100}}]}]}]}"#;

    fn sticker(path: &Path, json: &str) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).expect("creates"));
        zip.start_file("animation.json", zip::write::SimpleFileOptions::default())
            .expect("starts");
        zip.write_all(json.as_bytes()).expect("writes");
        zip.finish().expect("finishes");
    }

    #[test]
    fn a_sticker_is_converted_once() {
        let root = tempfile::tempdir().expect("temp");
        let (media, out) = (root.path().join("media"), root.path().join("lottie"));
        std::fs::create_dir_all(&media).expect("dirs");
        sticker(&media.join("a.was"), JSON);
        let first = convert(&media.join("a.was"), &media, &out).expect("converts");
        let bytes = std::fs::read(&first).expect("reads");
        assert!(bytes.starts_with(b"RIFF") && bytes.windows(4).any(|part| part == b"ANIM"));
        // The same sticker from another message: the file is there already.
        std::fs::copy(media.join("a.was"), media.join("b.was")).expect("copies");
        std::fs::write(&first, "kept").expect("writes");
        let again = convert(&media.join("b.was"), &media, &out);
        assert_eq!(again.as_deref(), Some(first.as_path()));
        assert_eq!(std::fs::read(&first).expect("reads"), b"kept");
    }

    #[test]
    fn a_file_elsewhere_or_no_sticker_is_refused() {
        let root = tempfile::tempdir().expect("temp");
        let (media, out) = (root.path().join("media"), root.path().join("lottie"));
        std::fs::create_dir_all(&media).expect("dirs");
        sticker(&root.path().join("private.was"), JSON);
        assert_eq!(convert(&media.join("../private.was"), &media, &out), None);
        assert_eq!(convert(&media.join("gone.was"), &media, &out), None);
        sticker(
            &media.join("huge.was"),
            &JSON.replace("\"w\":64", "\"w\":5000"),
        );
        assert_eq!(convert(&media.join("huge.was"), &media, &out), None);
        assert!(!out.exists());
    }

    #[test]
    fn pixels_lose_their_alpha_factor() {
        let half = egui::Color32::from_rgba_premultiplied(100, 0, 0, 128);
        let frame = egui::ColorImage::filled([1, 1], half);
        let pixel = straight(&frame).expect("converts").get_pixel(0, 0).0;
        assert_eq!(pixel[3], 128);
        assert!(pixel[0] > 190, "{pixel:?}");
    }
}
