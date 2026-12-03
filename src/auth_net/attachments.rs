use super::*;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use vox_protocol::direct::{
    ATTACHMENT_BLOCK, AttachmentAction, AttachmentResult, AttachmentScope, DirectAction,
    DirectResult, MAX_ATTACHMENT_SIZE,
};
use zeroize::{ZeroizeOnDrop, Zeroizing};

const PREFIX: &str = "\0vox-file-v1:";

#[derive(Serialize, Deserialize, ZeroizeOnDrop)]
pub(crate) struct Attachment {
    pub object: [u8; 16],
    pub epoch: u64,
    pub size: u32,
    pub name: String,
    key: [u8; 32],
}

impl Attachment {
    pub fn from_message(text: &str) -> Option<Self> {
        let encoded = text.strip_prefix(PREFIX)?;
        if encoded.len() > 1024 {
            return None;
        }
        let bytes = Zeroizing::new(hex::decode(encoded).ok()?);
        let attachment: Self = postcard::from_bytes(&bytes).ok()?;
        (valid_name(&attachment.name)
            && (1..=MAX_ATTACHMENT_SIZE).contains(&(attachment.size as usize)))
        .then_some(attachment)
    }

    pub(crate) fn is_image(&self) -> bool {
        Path::new(&self.name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "webp"
                )
            })
    }

    pub fn message(&self) -> Result<String> {
        let data = Zeroizing::new(postcard::to_allocvec(self)?);
        Ok(format!("{PREFIX}{}", hex::encode(&*data)))
    }

    fn key(&self) -> Result<LessSafeKey> {
        Ok(LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &self.key)
                .map_err(|_| anyhow::anyhow!("Could not initialize file encryption"))?,
        ))
    }

    fn count(&self) -> u32 {
        (self.size as usize).div_ceil(ATTACHMENT_BLOCK) as u32
    }

    fn block_len(&self, index: u32) -> usize {
        ATTACHMENT_BLOCK.min(self.size as usize - index as usize * ATTACHMENT_BLOCK)
    }

    fn aad(&self, scope: AttachmentScope, index: u32) -> [u8; 58] {
        let (id, group) = match scope {
            AttachmentScope::Direct(id) => (id, false),
            AttachmentScope::Group(id) => (id, true),
        };
        let mut aad = [0; 58];
        aad[..8].copy_from_slice(b"voxfile1");
        aad[8..24].copy_from_slice(&id);
        aad[24..40].copy_from_slice(&self.object);
        aad[40] = u8::from(group);
        aad[41..49].copy_from_slice(&self.epoch.to_be_bytes());
        aad[49..53].copy_from_slice(&self.size.to_be_bytes());
        aad[53..57].copy_from_slice(&index.to_be_bytes());
        aad[57] = u8::from(index + 1 == self.count());
        aad
    }
}

impl Client {
    pub(crate) async fn upload_attachment(
        &self,
        session: &str,
        scope: AttachmentScope,
        epoch: u64,
        path: &Path,
    ) -> Result<Attachment> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_name(name))
            .context("Choose a file with a valid name")?;
        let mut file = fs::File::open(path)?;
        let metadata = file.metadata()?;
        let size = usize::try_from(metadata.len())?;
        ensure!(
            metadata.is_file() && (1..=MAX_ATTACHMENT_SIZE).contains(&size),
            "Choose a file up to 8 MiB"
        );
        let mut attachment = Attachment {
            object: [0; 16],
            epoch,
            size: size.try_into()?,
            name: name.into(),
            key: [0; 32],
        };
        SysRng
            .try_fill_bytes(&mut attachment.object)
            .map_err(|_| anyhow::anyhow!("Could not create attachment identifier"))?;
        SysRng
            .try_fill_bytes(&mut attachment.key)
            .map_err(|_| anyhow::anyhow!("Could not generate attachment key"))?;
        let key = attachment.key()?;
        for index in 0..attachment.count() {
            let mut chunk = Zeroizing::new(vec![0; attachment.block_len(index)]);
            file.read_exact(&mut chunk)?;
            key.seal_in_place_append_tag(
                nonce(index),
                Aad::from(attachment.aad(scope, index)),
                &mut *chunk,
            )
            .map_err(|_| anyhow::anyhow!("Could not encrypt attachment"))?;
            let ciphertext = std::mem::take(&mut *chunk);
            let result = self
                .attachment_request(
                    session,
                    AttachmentAction::Put {
                        scope,
                        object: attachment.object,
                        epoch,
                        count: attachment.count(),
                        index,
                        ciphertext,
                    },
                )
                .await?;
            ensure!(
                matches!(result, AttachmentResult::Stored),
                "File upload was refused"
            );
        }
        ensure!(
            file.read(&mut [0])? == 0,
            "The file changed while uploading"
        );
        Ok(attachment)
    }

    pub(crate) async fn download_attachment(
        &self,
        session: &str,
        scope: AttachmentScope,
        attachment: &Attachment,
        path: &Path,
    ) -> Result<()> {
        let contents = self.read_attachment(session, scope, attachment).await?;
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(path)?;
        if let Err(error) = file.write_all(&contents).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error.into());
        }
        Ok(())
    }

    pub(super) async fn read_attachment(
        &self,
        session: &str,
        scope: AttachmentScope,
        attachment: &Attachment,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let key = attachment.key()?;
        let mut contents = Zeroizing::new(Vec::with_capacity(attachment.size as usize));
        for index in 0..attachment.count() {
            let result = self
                .attachment_request(
                    session,
                    AttachmentAction::Read {
                        scope,
                        object: attachment.object,
                        index,
                    },
                )
                .await?;
            let AttachmentResult::Block(chunk) = result else {
                anyhow::bail!("The attachment is unavailable for this device");
            };
            ensure!(
                chunk.len() == attachment.block_len(index) + AES_256_GCM.tag_len(),
                "Attachment block has the wrong length"
            );
            let mut chunk = Zeroizing::new(chunk);
            let bytes = key
                .open_in_place(
                    nonce(index),
                    Aad::from(attachment.aad(scope, index)),
                    &mut chunk,
                )
                .map_err(|_| anyhow::anyhow!("Attachment integrity check failed"))?;
            contents.extend_from_slice(bytes);
        }
        Ok(contents)
    }

    pub(crate) async fn attachment_thumbnail(
        &self,
        owner: &str,
        session: &str,
        scope: AttachmentScope,
        attachment: &Attachment,
    ) -> Result<image::RgbaImage> {
        let store = self.device_store(owner)?;
        let mut digest = sha2::Sha256::new();
        digest.update(attachment.aad(scope, 0));
        digest.update(attachment.key);
        let key = format!("image-v1-{}", hex::encode(digest.finalize()));
        if let Ok(Some(bytes)) = store.read_thumbnail(&key)
            && let Some(bitmap) = thumbnail_from_cache(&bytes)
        {
            // An attachment can be revoked independently of its chat.
            let reply = self
                .attachment_request(
                    session,
                    AttachmentAction::Read {
                        scope,
                        object: attachment.object,
                        index: 0,
                    },
                )
                .await?;
            ensure!(
                matches!(reply, AttachmentResult::Block(_)),
                "Attachment access was revoked"
            );
            return Ok(bitmap);
        }
        let bytes = self.read_attachment(session, scope, attachment).await?;
        let mut reader =
            image::ImageReader::new(std::io::Cursor::new(&*bytes)).with_guessed_format()?;
        ensure!(
            matches!(
                reader.format(),
                Some(
                    image::ImageFormat::Png
                        | image::ImageFormat::Jpeg
                        | image::ImageFormat::Gif
                        | image::ImageFormat::WebP
                )
            ),
            "Unsupported image"
        );
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(80 * 1024 * 1024);
        reader.limits(limits);
        let image = reader.decode()?;
        let mut bitmap = if image.width() > 320 || image.height() > 256 {
            image.thumbnail(320, 256)
        } else {
            image
        }
        .into_rgba8();
        for pixel in bitmap.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        let mut record = Zeroizing::new(Vec::with_capacity(bitmap.as_raw().len() + 8));
        record.extend_from_slice(&bitmap.width().to_le_bytes());
        record.extend_from_slice(&bitmap.height().to_le_bytes());
        record.extend_from_slice(bitmap.as_raw());
        let _ = store.save_thumbnail(&key, &record);
        Ok(bitmap)
    }

    async fn attachment_request(
        &self,
        session: &str,
        action: AttachmentAction,
    ) -> Result<AttachmentResult> {
        // A block upload is idempotent for the same object, index and ciphertext.
        let mut retries = 2;
        loop {
            let reply = self
                .call(Operation::Direct {
                    session: session.into(),
                    action: DirectAction::Attachment(action.clone()),
                })
                .await;
            let delay = match reply {
                Ok(Outcome::Direct(DirectResult::Attachment(result))) => return Ok(result),
                Ok(Outcome::Rejected {
                    code: vox_protocol::auth::AuthError::RateLimited,
                    retry_after_seconds,
                }) if retries > 0 && retry_after_seconds <= 2 => {
                    Duration::from_secs(u64::from(retry_after_seconds))
                }
                Ok(Outcome::Rejected { code, .. }) => {
                    anyhow::bail!("File transfer was refused: {code:?}")
                }
                Ok(_) => anyhow::bail!("The server did not return an attachment response"),
                Err(_) if retries > 0 => Duration::from_millis(250),
                Err(error) => return Err(error),
            };
            retries -= 1;
            tokio::time::sleep(delay).await;
        }
    }
}

fn thumbnail_from_cache(bytes: &[u8]) -> Option<image::RgbaImage> {
    let width = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let height = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    if width == 0
        || width > 320
        || height == 0
        || height > 256
        || bytes.len() != 8 + (width * height * 4) as usize
    {
        return None;
    }
    image::RgbaImage::from_raw(width, height, bytes[8..].to_vec())
}

#[cfg(test)]
mod thumbnail_tests {
    use super::thumbnail_from_cache;

    #[test]
    fn rejects_invalid_dimensions_and_trailing_pixels() {
        let mut bytes = vec![1, 0, 0, 0, 1, 0, 0, 0, 11, 22, 33, 44];
        assert_eq!(
            thumbnail_from_cache(&bytes).unwrap().as_raw(),
            &[11, 22, 33, 44]
        );
        bytes.push(0);
        assert!(thumbnail_from_cache(&bytes).is_none());
        bytes[3] = 255;
        assert!(thumbnail_from_cache(&bytes[..12]).is_none());
    }
}

fn nonce(index: u32) -> Nonce {
    let mut nonce = [0; 12];
    nonce[8..].copy_from_slice(&index.to_be_bytes());
    Nonce::assume_unique_for_key(nonce)
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
}
