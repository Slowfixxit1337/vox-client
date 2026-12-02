#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_portable_and_bound_to_account_and_key() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let key = RecoveryKey::generate()?;
        let archive = Archive {
            peer: "bob".into(),
            entries: vec![
                Entry::Text {
                    mine: false,
                    text: "before snapshot".into(),
                },
                Entry::File {
                    mine: true,
                    name: "sample.wav".into(),
                    bytes: vec![1, 2, 3],
                },
            ],
        };
        archive.save(directory.path(), "example:443", "alice", &key)?;
        let imported = RecoveryKey::parse(&key.encoded())?;
        assert_eq!(
            Archive::load(directory.path(), "example:443", "alice", &imported)?,
            archive
        );
        assert!(Archive::load(directory.path(), "example:443", "bob", &imported).is_err());
        assert!(
            Archive::load(
                directory.path(),
                "example:443",
                "alice",
                &RecoveryKey::generate()?
            )
            .is_err()
        );
        assert!(
            archive
                .save(directory.path(), "example:443", "alice", &key)
                .is_err()
        );
        let path = directory.path().join(FILE);
        let mut ciphertext = std::fs::read(&path)?;
        assert!(
            !ciphertext
                .windows(15)
                .any(|bytes| bytes == b"before snapshot")
        );
        *ciphertext.last_mut().unwrap() ^= 1;
        std::fs::write(path, ciphertext)?;
        assert!(Archive::load(directory.path(), "example:443", "alice", &imported).is_err());
        Ok(())
    }
}
use super::{Attachment, Client};
use anyhow::{Context, Result, ensure};
use rand::{TryRng, rngs::SysRng};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};
use vox_protocol::direct::{AttachmentScope, DirectRequest};
use zeroize::{ZeroizeOnDrop, Zeroizing};

const FILE: &str = "vox-dm.v1";
const MAGIC: &[u8] = b"VOX-DM\x01";
const LIMIT: usize = 64 * 1024 * 1024;

#[derive(ZeroizeOnDrop)]
pub(crate) struct RecoveryKey([u8; 32]);

impl RecoveryKey {
    pub(crate) fn generate() -> Result<Self> {
        let mut key = Self([0; 32]);
        SysRng.try_fill_bytes(&mut key.0)?;
        Ok(key)
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut key = Self([0; 32]);
        hex::decode_to_slice(text.trim(), &mut key.0)
            .context("Expected a 64-digit recovery key")?;
        ensure!(key.0 != [0; 32], "Invalid recovery key");
        Ok(key)
    }

    pub(crate) fn encoded(&self) -> String {
        hex::encode(self.0)
    }

    fn cipher(&self) -> Result<LessSafeKey> {
        Ok(LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, &self.0)
                .map_err(|_| anyhow::anyhow!("Invalid recovery key"))?,
        ))
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize, ZeroizeOnDrop)]
pub(crate) struct Archive {
    pub(crate) peer: String,
    pub(crate) entries: Vec<Entry>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, ZeroizeOnDrop)]
pub(crate) enum Entry {
    Text {
        mine: bool,
        text: String,
    },
    File {
        mine: bool,
        name: String,
        bytes: Vec<u8>,
    },
}

impl Archive {
    fn save(&self, directory: &Path, origin: &str, owner: &str, key: &RecoveryKey) -> Result<()> {
        let mut bytes = Zeroizing::new(postcard::to_allocvec(self)?);
        ensure!(bytes.len() <= LIMIT, "The snapshot exceeds 64 MiB");
        let mut nonce = [0; 12];
        SysRng.try_fill_bytes(&mut nonce)?;
        key.cipher()?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(associated_data(origin, owner)?),
                &mut *bytes,
            )
            .map_err(|_| anyhow::anyhow!("Could not encrypt the archive"))?;
        let path = directory.join(FILE);
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Err(error) = file
            .write_all(MAGIC)
            .and_then(|_| file.write_all(&nonce))
            .and_then(|_| file.write_all(&bytes))
            .and_then(|_| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error.into());
        }
        Ok(())
    }

    fn load(directory: &Path, origin: &str, owner: &str, key: &RecoveryKey) -> Result<Self> {
        let mut file = fs::File::open(directory.join(FILE))?;
        let mut magic = [0; MAGIC.len()];
        file.read_exact(&mut magic)?;
        ensure!(magic == MAGIC, "Unsupported snapshot format");
        let mut nonce = [0; 12];
        file.read_exact(&mut nonce)?;
        let mut bytes = Zeroizing::new(Vec::new());
        let max = LIMIT + AES_256_GCM.tag_len();
        file.take((max + 1) as u64).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= max, "The snapshot exceeds 64 MiB");
        let contents = key
            .cipher()?
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(associated_data(origin, owner)?),
                &mut bytes,
            )
            .map_err(|_| {
                anyhow::anyhow!("Archive integrity, account or recovery key check failed")
            })?;
        let (archive, trailing): (Self, _) = postcard::take_from_bytes(contents)?;
        ensure!(trailing.is_empty(), "Invalid snapshot data");
        ensure!(
            archive.entries.iter().all(|entry| match entry {
                Entry::Text { .. } => true,
                Entry::File { name, bytes, .. } =>
                    super::attachments::valid_name(name)
                        && (1..=vox_protocol::direct::MAX_ATTACHMENT_SIZE).contains(&bytes.len()),
            }),
            "Invalid archived attachment"
        );
        Ok(archive)
    }

    pub(crate) fn write_attachment(&self, index: usize, path: &Path) -> Result<()> {
        let Some(Entry::File { bytes, .. }) = self.entries.get(index) else {
            anyhow::bail!("Archived attachment is unavailable");
        };
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .open(path)?;
        if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error.into());
        }
        Ok(())
    }
}

fn associated_data(origin: &str, owner: &str) -> Result<Vec<u8>> {
    Ok(postcard::to_allocvec(&(
        MAGIC,
        origin,
        owner.to_ascii_lowercase(),
    ))?)
}

impl Client {
    pub(crate) async fn export_dm_archive(
        &self,
        owner: &str,
        session: &str,
        request: &DirectRequest,
        directory: &Path,
        key: &RecoveryKey,
    ) -> Result<()> {
        let snapshot = self.sync_direct_chat(owner, session, request, None).await?;
        ensure!(
            snapshot.ready && !snapshot.queued,
            "Sync this chat before exporting"
        );
        let mut archive = Archive {
            peer: request.username.clone(),
            entries: Vec::new(),
        };
        let mut size = 0;
        for message in snapshot.messages {
            let entry = if let Some(file) = Attachment::from_message(&message.text) {
                size += file.size as usize;
                ensure!(size <= LIMIT, "The snapshot exceeds 64 MiB");
                let mut bytes = self
                    .read_attachment(session, AttachmentScope::Direct(request.id), &file)
                    .await?;
                Entry::File {
                    mine: message.mine,
                    name: file.name.clone(),
                    bytes: std::mem::take(&mut *bytes),
                }
            } else {
                size += message.text.len();
                ensure!(size <= LIMIT, "The snapshot exceeds 64 MiB");
                Entry::Text {
                    mine: message.mine,
                    text: message.text,
                }
            };
            archive.entries.push(entry);
        }
        archive.save(directory, self.address.authority(), owner, key)
    }

    pub(crate) fn import_dm_archive(
        &self,
        owner: &str,
        directory: &Path,
        key: &RecoveryKey,
    ) -> Result<Archive> {
        Archive::load(directory, self.address.authority(), owner, key)
    }
}
