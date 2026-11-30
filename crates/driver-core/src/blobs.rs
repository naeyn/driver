//! Image blobs: each image the core sees (sent with a message, or in a tool result) is
//! written once to `<root>/blobs/<sha256>.<ext>`. Events carry an [`ImageRef`], never
//! the bytes; the adapter reads the file back when it sends the image to the backend.

use std::path::PathBuf;

use base64::Engine as _;
use driver_proto::methods::ImageInput;
use driver_proto::{image_ext, ImageRef, IMAGE_MEDIA_TYPES, MAX_IMAGES_PER_MESSAGE, MAX_IMAGE_BYTES};
use sha2::{Digest as _, Sha256};

use driver_proto::ErrorCode;

use crate::error::{CoreError, CoreResult};

/// An image ready for the backend: media type and base64 bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageData {
    pub media_type: String,
    pub data: String,
}

fn internal(msg: String) -> CoreError {
    CoreError::new(ErrorCode::InternalError, msg)
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `s` looks like a blob hash (64 lowercase hex digits). It becomes a file name.
pub fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Check the media type and size of one image; the error names what is wrong.
pub fn check(media_type: &str, len: u64) -> Result<(), String> {
    if !IMAGE_MEDIA_TYPES.contains(&media_type) {
        return Err(format!(
            "unsupported image type {media_type:?}: send png, jpeg, gif or webp"
        ));
    }
    if len == 0 {
        return Err("empty image".into());
    }
    if len > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large ({:.1} MB): at most {} MB each",
            len as f64 / 1_048_576.0,
            MAX_IMAGE_BYTES / 1_048_576
        ));
    }
    Ok(())
}

/// Where blobs live.
#[derive(Clone, Debug)]
pub struct Blobs {
    pub dir: PathBuf,
}

impl Blobs {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Blobs { dir: dir.into() }
    }

    pub fn path(&self, r: &ImageRef) -> PathBuf {
        self.dir.join(r.file_name())
    }

    /// Store `bytes` (already checked) and return its reference. Writing is skipped when
    /// the blob exists (same hash, same bytes).
    pub fn put(&self, media_type: &str, bytes: &[u8]) -> CoreResult<ImageRef> {
        let r = ImageRef {
            sha256: sha256_hex(bytes),
            media_type: media_type.to_string(),
            size: bytes.len() as u64,
        };
        let path = self.path(&r);
        if !path.is_file() {
            std::fs::create_dir_all(&self.dir)
                .map_err(|e| internal(format!("blob dir: {e}")))?;
            // Write beside it and rename, so a reader never sees half a file.
            let tmp = self.dir.join(format!("{}.tmp{}", r.sha256, std::process::id()));
            std::fs::write(&tmp, bytes)
                .and_then(|_| std::fs::rename(&tmp, &path))
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp);
                    internal(format!("writing blob: {e}"))
                })?;
        }
        Ok(r)
    }

    /// Decode, check and store the images of a message. Nothing is stored unless all of
    /// them pass: a refusal (`InvalidParams`) has no side effects.
    pub fn ingest(&self, images: &[ImageInput]) -> CoreResult<Vec<ImageRef>> {
        if images.len() > MAX_IMAGES_PER_MESSAGE {
            return Err(CoreError::invalid_params(format!(
                "too many images ({}): at most {MAX_IMAGES_PER_MESSAGE} per message",
                images.len()
            )));
        }
        let mut decoded = Vec::with_capacity(images.len());
        for (i, im) in images.iter().enumerate() {
            let media = im.media_type.trim().to_ascii_lowercase();
            let media = if media == "image/jpg" { "image/jpeg".to_string() } else { media };
            if image_ext(&media).is_none() {
                return Err(CoreError::invalid_params(format!(
                    "image {}: unsupported image type {:?}: send png, jpeg, gif or webp",
                    i + 1,
                    im.media_type
                )));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(im.data.trim())
                .map_err(|e| CoreError::invalid_params(format!("image {}: bad base64 ({e})", i + 1)))?;
            check(&media, bytes.len() as u64)
                .map_err(|e| CoreError::invalid_params(format!("image {}: {e}", i + 1)))?;
            decoded.push((media, bytes));
        }
        decoded.iter().map(|(m, b)| self.put(m, b)).collect()
    }

    /// The stored image as base64, for the backend.
    pub fn load(&self, r: &ImageRef) -> CoreResult<ImageData> {
        let bytes = std::fs::read(self.path(r))
            .map_err(|e| internal(format!("image {} is missing: {e}", r.sha256)))?;
        Ok(ImageData {
            media_type: r.media_type.clone(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }

    /// The stored blob with this hash, whatever its extension.
    pub fn find(&self, sha256: &str) -> Option<(PathBuf, ImageRef)> {
        if !is_hash(sha256) {
            return None;
        }
        IMAGE_MEDIA_TYPES.iter().find_map(|m| {
            let r = ImageRef { sha256: sha256.to_string(), media_type: m.to_string(), size: 0 };
            let p = self.path(&r);
            let size = std::fs::metadata(&p).ok()?.len();
            Some((p.clone(), ImageRef { size, ..r }))
        })
    }
}

/// An image block of a tool result: decode and check it, `None` when it is not one the
/// core keeps (unknown type, too large, not base64).
pub fn decode_block(media_type: &str, data: &str) -> Option<(String, Vec<u8>)> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
    check(media_type, bytes.len() as u64).ok()?;
    Some((media_type.to_string(), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

    fn input(media: &str, data: &str) -> ImageInput {
        ImageInput { media_type: media.into(), data: data.into() }
    }

    #[test]
    fn ingest_stores_once_by_hash() {
        let dir = tempfile::tempdir().unwrap();
        let b = Blobs::new(dir.path().join("blobs"));
        let refs = b.ingest(&[input("image/png", PNG_1X1), input("image/png", PNG_1X1)]).unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0], refs[1]);
        assert!(is_hash(&refs[0].sha256));
        assert_eq!(refs[0].size, 70);
        let files: Vec<_> = std::fs::read_dir(&b.dir).unwrap().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(b.load(&refs[0]).unwrap().data, PNG_1X1);
        let (p, found) = b.find(&refs[0].sha256).unwrap();
        assert_eq!(found, refs[0]);
        assert!(p.ends_with(format!("{}.png", refs[0].sha256)));
    }

    #[test]
    fn ingest_refuses_without_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let b = Blobs::new(dir.path().join("blobs"));
        let e = b.ingest(&[input("image/png", PNG_1X1), input("image/bmp", PNG_1X1)]).unwrap_err();
        assert!(e.to_string().contains("unsupported image type"), "{e}");
        assert!(!b.dir.exists());
        let e = b.ingest(&[input("image/png", "not base64!")]).unwrap_err();
        assert!(e.to_string().contains("bad base64"), "{e}");
        let big = base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_IMAGE_BYTES as usize + 1]);
        let e = b.ingest(&[input("image/png", &big)]).unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        let many = vec![input("image/png", PNG_1X1); MAX_IMAGES_PER_MESSAGE + 1];
        assert!(b.ingest(&many).unwrap_err().to_string().contains("too many images"));
        assert!(b.find("../etc").is_none());
    }
}
