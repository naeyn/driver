//! Images attached to a message in a composer (pasted with Ctrl+V or dropped files), shown as
//! thumbnails above the field until the message is sent; and the thumbnails of images in the
//! transcript, which open full size in the system viewer.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::core::{Attachment, ImageFile};

/// Most images per message and bytes per image (the core refuses more).
pub const MAX_IMAGES: usize = driver_proto::MAX_IMAGES_PER_MESSAGE;
pub const MAX_BYTES: u64 = driver_proto::MAX_IMAGE_BYTES;

/// Thumbnail edge, in the composer and in the transcript (fixed, so rows measure the same).
const THUMB: f32 = 64.;

/// An image the core takes, from clipboard or file bytes: png, jpeg, gif and webp as they are;
/// a bitmap (what a Windows screenshot puts on the clipboard) becomes PNG; other formats are
/// refused.
pub fn from_bytes(format: ImageFormat, bytes: Vec<u8>) -> Result<Attachment, String> {
    let (format, bytes) = match format {
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Webp => (format, bytes),
        ImageFormat::Bmp => (ImageFormat::Png, bmp_to_png(&bytes)?),
        other => return Err(format!("{} images cannot be sent: use png, jpeg, gif or webp", other.mime_type())),
    };
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(Attachment { media_type: format.mime_type().to_string(), bytes })
}

fn too_large(len: u64) -> String {
    format!("image too large ({:.1} MB): at most {} MB each", len as f64 / 1_048_576.0, MAX_BYTES / 1_048_576)
}

fn bmp_to_png(bmp: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory_with_format(bmp, image::ImageFormat::Bmp).map_err(|e| format!("cannot read the pasted bitmap: {e}"))?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).map_err(|e| format!("cannot convert the pasted bitmap: {e}"))?;
    Ok(out.into_inner())
}

/// Image format by file extension; `None` for a file that is not an image.
pub fn format_of(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        _ => return None,
    })
}

/// The images of a paste and what was refused. A paste with text gives neither (the field
/// inserts the text), even when the source app put a picture of it beside the text, as
/// spreadsheets do.
pub fn from_clipboard(item: &ClipboardItem) -> (Vec<Attachment>, Vec<String>) {
    let (mut ok, mut refused) = (Vec::new(), Vec::new());
    let has_text = item.entries().iter().any(|e| matches!(e, ClipboardEntry::String(s) if !s.text().trim().is_empty()));
    if has_text {
        return (ok, refused);
    }
    for e in item.entries() {
        match e {
            ClipboardEntry::Image(img) => match from_bytes(img.format, img.bytes.clone()) {
                Ok(a) => ok.push(a),
                Err(e) => refused.push(e),
            },
            ClipboardEntry::ExternalPaths(p) => {
                let (a, r) = from_paths(p.paths());
                ok.extend(a);
                refused.extend(r);
            }
            _ => {}
        }
    }
    (ok, refused)
}

/// Image files (dropped, or copied in a file manager); files that are not images are skipped.
pub fn from_paths(paths: &[PathBuf]) -> (Vec<Attachment>, Vec<String>) {
    let (mut ok, mut refused) = (Vec::new(), Vec::new());
    for p in paths {
        let Some(format) = format_of(p) else { continue };
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // A bitmap shrinks as PNG; anything else must fit as it is.
        let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if format != ImageFormat::Bmp && len > MAX_BYTES {
            refused.push(format!("{name}: {}", too_large(len)));
            continue;
        }
        match std::fs::read(p).map_err(|e| e.to_string()).and_then(|b| from_bytes(format, b)) {
            Ok(a) => ok.push(a),
            Err(e) => refused.push(format!("{name}: {e}")),
        }
    }
    (ok, refused)
}

/// The images waiting in a composer.
#[derive(Default)]
pub struct Tray {
    items: Vec<(Attachment, Arc<Image>)>,
}

impl Tray {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Adds images; returns a note when some did not fit in one message.
    pub fn add(&mut self, new: Vec<Attachment>) -> Option<String> {
        let mut dropped = 0;
        for a in new {
            if self.items.len() >= MAX_IMAGES {
                dropped += 1;
                continue;
            }
            let format = ImageFormat::from_mime_type(&a.media_type).unwrap_or(ImageFormat::Png);
            let image = Arc::new(Image::from_bytes(format, a.bytes.clone()));
            self.items.push((a, image));
        }
        (dropped > 0).then(|| format!("At most {MAX_IMAGES} images per message: {dropped} not attached."))
    }

    pub fn remove(&mut self, ix: usize) {
        if ix < self.items.len() {
            self.items.remove(ix);
        }
    }

    /// The images to send; the tray is empty afterwards.
    pub fn take(&mut self) -> Vec<Attachment> {
        self.items.drain(..).map(|(a, _)| a).collect()
    }

    /// Thumbnails with a remove button each; `None` when nothing is attached.
    pub fn render(&self, on_remove: impl Fn(usize, &mut Window, &mut App) + 'static, cx: &App) -> Option<AnyElement> {
        if self.items.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let on_remove = Rc::new(on_remove);
        Some(
            h_flex()
                .flex_wrap()
                .gap_2()
                .px_3()
                .pt_2()
                .children(self.items.iter().enumerate().map(|(i, (_, image))| {
                    let on_remove = on_remove.clone();
                    div()
                        .relative()
                        .size(px(THUMB))
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .overflow_hidden()
                        .child(img(image.clone()).size_full().object_fit(ObjectFit::Cover))
                        .child(
                            div().absolute().top_0p5().right_0p5().child(
                                Button::new(("remove-image", i))
                                    .xsmall()
                                    .ghost()
                                    .bg(theme.background.opacity(0.85))
                                    .icon(IconName::Close)
                                    .tooltip("Remove")
                                    .on_click(move |_, window, cx| on_remove(i, window, cx)),
                            ),
                        )
                }))
                .into_any_element(),
        )
    }
}

/// Transcript thumbnails; a click opens the image in the system viewer. `key` keeps element ids
/// apart between rows.
pub fn thumbs(key: usize, images: &[ImageFile], cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .flex_wrap()
        .gap_2()
        .children(images.iter().enumerate().map(|(i, f)| {
            let path = f.path.clone();
            div()
                .id(ElementId::NamedInteger(format!("img-{key}").into(), i as u64))
                .size(px(THUMB))
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .cursor_pointer()
                .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("Open full size").build(window, cx))
                .on_click(move |_, _, cx| cx.open_with_system(&path))
                .child(img(f.path.clone()).size_full().object_fit(ObjectFit::Cover))
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{Attachment, ClipboardEntry, ClipboardItem, Image, ImageFormat, MAX_BYTES, MAX_IMAGES, Tray, from_bytes, from_clipboard, from_paths};

    fn bmp() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(3, 2, image::Rgb([10, 20, 30]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Bmp).unwrap();
        out.into_inner()
    }

    #[test]
    fn clipboard_images_become_attachments() {
        // A screenshot on the Windows clipboard is a bitmap: it is sent as PNG.
        let item = ClipboardItem::new_image(&Image::from_bytes(ImageFormat::Bmp, bmp()));
        let (ok, refused) = from_clipboard(&item);
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].media_type, "image/png");
        assert!(ok[0].bytes.starts_with(b"\x89PNG"));

        let png = ok[0].bytes.clone();
        let (ok, _) = from_clipboard(&ClipboardItem::new_image(&Image::from_bytes(ImageFormat::Png, png.clone())));
        assert_eq!(ok, vec![Attachment { media_type: "image/png".into(), bytes: png.clone() }]);

        // Text stays text: the field inserts it, also when an image of it comes along.
        let (ok, refused) = from_clipboard(&ClipboardItem::new_string("hello".into()));
        assert!(ok.is_empty() && refused.is_empty());
        let mut both = ClipboardItem::new_string("A1\tB1".into());
        both.entries.push(ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, png.clone())));
        let (ok, refused) = from_clipboard(&both);
        assert!(ok.is_empty() && refused.is_empty());

        let (ok, refused) = from_clipboard(&ClipboardItem::new_image(&Image::from_bytes(ImageFormat::Tiff, vec![1, 2])));
        assert!(ok.is_empty());
        assert!(refused[0].contains("image/tiff"), "{refused:?}");

        let big = vec![0; MAX_BYTES as usize + 1];
        assert!(from_bytes(ImageFormat::Jpeg, big).unwrap_err().contains("too large"));
    }

    #[test]
    fn files_by_extension() {
        let dir = std::env::temp_dir().join(format!("driver-shell-attach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("Shot.BMP");
        std::fs::write(&shot, bmp()).unwrap();
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "x").unwrap();
        let (ok, refused) = from_paths(&[shot, notes, dir.join("gone.png")]);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].media_type, "image/png");
        assert_eq!(refused.len(), 1, "the missing file: {refused:?}");
        assert!(refused[0].starts_with("gone.png: "));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tray_caps_and_takes() {
        let mut t = Tray::default();
        let a = Attachment { media_type: "image/png".into(), bytes: vec![1] };
        assert_eq!(t.add(vec![a.clone(); MAX_IMAGES - 1]), None);
        assert!(t.add(vec![a.clone(); 3]).unwrap().contains("2 not attached"));
        t.remove(0);
        t.remove(99);
        assert_eq!(t.take().len(), MAX_IMAGES - 1);
        assert!(t.is_empty());
    }
}
