use super::*;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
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
