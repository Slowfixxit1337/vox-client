//! RFC 9605 frame protection with AES_128_GCM_SHA256_128.

#[cfg(test)]
mod tests {
    use super::{Receiver, Result, Sender, VoiceEpoch, voice_group_id};
    use openmls::prelude::*;
    use openmls_rust_crypto::OpenMlsRustCrypto;
    use openmls_traits::signatures::{Signer, SignerError};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    struct TestDevice(Ed25519KeyPair);

    impl TestDevice {
        fn credential(&self, id: u8) -> CredentialWithKey {
            CredentialWithKey {
                credential: BasicCredential::new(vec![id]).into(),
                signature_key: self.0.public_key().as_ref().to_vec().into(),
            }
        }
    }

    impl Signer for TestDevice {
        fn sign(&self, payload: &[u8]) -> std::result::Result<Vec<u8>, SignerError> {
            Ok(self.0.sign(payload).as_ref().to_vec())
        }

        fn signature_scheme(&self) -> SignatureScheme {
            SignatureScheme::ED25519
        }
    }

    #[test]
    fn three_mls_devices_encrypt_and_removal_rotates_audio_keys() -> Result<()> {
        use openmls::prelude::tls_codec::Deserialize as _;
        let channel = [7; 16];
        let generation = 9;
        let [a, b, c] = [1u8, 2, 3]
            .map(|id| TestDevice(Ed25519KeyPair::from_seed_unchecked(&[id; 32]).unwrap()));
        let [pa, pb, pc] = std::array::from_fn::<_, 3, _>(|_| OpenMlsRustCrypto::default());
        let suite = Ciphersuite::MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519;
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(suite)
            .use_ratchet_tree_extension(true)
            .build();
        let mut ga = MlsGroup::new_with_group_id(
            &pa,
            &a,
            &config,
            voice_group_id(channel, generation),
            a.credential(1),
        )?;
        let kb = KeyPackage::builder().build(suite, &pb, &b, b.credential(2))?;
        let kc = KeyPackage::builder().build(suite, &pc, &c, c.credential(3))?;
        let (_, welcome, _) = ga.add_members(
            &pa,
            &a,
            &[kb.key_package().clone(), kc.key_package().clone()],
        )?;
        ga.merge_pending_commit(&pa)?;
        let welcome = MlsMessageIn::tls_deserialize_exact(welcome.to_bytes()?)?;
        let MlsMessageBodyIn::Welcome(welcome) = welcome.extract() else {
            anyhow::bail!("Expected a Welcome");
        };
        let mut gb =
            StagedWelcome::new_from_welcome(&pb, config.join_config(), welcome.clone(), None)?
                .into_group(&pb)?;
        let gc = StagedWelcome::new_from_welcome(&pc, config.join_config(), welcome, None)?
            .into_group(&pc)?;
        let indexes = [
            ga.own_leaf_index(),
            gb.own_leaf_index(),
            gc.own_leaf_index(),
        ]
        .map(|index| index.u32());
        let mut epochs = [
            VoiceEpoch::from_mls(&ga, pa.crypto(), channel, generation)?,
            VoiceEpoch::from_mls(&gb, pb.crypto(), channel, generation)?,
            VoiceEpoch::from_mls(&gc, pc.crypto(), channel, generation)?,
        ];
        let packets: Vec<_> = epochs
            .iter_mut()
            .zip([b'a', b'b', b'c'])
            .map(|(epoch, byte)| epoch.sender.seal(b"audio", &[byte]))
            .collect::<Result<_>>()?;
        for (index, epoch) in epochs.iter_mut().enumerate() {
            for (sender, (&leaf, packet)) in indexes.iter().zip(&packets).enumerate() {
                if index != sender {
                    assert_eq!(
                        epoch
                            .receivers
                            .get_mut(&leaf)
                            .unwrap()
                            .open(b"audio", packet)?,
                        [b'a' + sender as u8]
                    );
                }
            }
        }
        assert!(VoiceEpoch::from_mls(&ga, pa.crypto(), channel, generation + 1).is_err());
        let (commit, _, _) = ga.remove_members(&pa, &a, &[gc.own_leaf_index()])?;
        ga.merge_pending_commit(&pa)?;
        let commit =
            MlsMessageIn::tls_deserialize_exact(commit.to_bytes()?)?.try_into_protocol_message()?;
        let processed = gb.process_message(&pb, commit)?;
        let ProcessedMessageContent::StagedCommitMessage(commit) = processed.into_content() else {
            anyhow::bail!("Expected a staged Commit");
        };
        gb.merge_staged_commit(&pb, *commit)?;
        let mut next = VoiceEpoch::from_mls(&ga, pa.crypto(), channel, generation)?;
        let new_audio = next.sender.seal(b"audio", b"after removal")?;
        let mut retained = VoiceEpoch::from_mls(&gb, pb.crypto(), channel, generation)?;
        assert_eq!(
            retained
                .receivers
                .get_mut(&indexes[0])
                .unwrap()
                .open(b"audio", &new_audio)?,
            b"after removal"
        );
        assert!(
            epochs[2]
                .receivers
                .get_mut(&indexes[0])
                .unwrap()
                .open(b"audio", &new_audio)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn rfc9605_aes128_gcm_vector() -> anyhow::Result<()> {
        let secret = hex::decode("000102030405060708090a0b0c0d0e0f")?
            .try_into()
            .unwrap();
        let metadata = b"IETF SFrame WG";
        let clear = b"draft-ietf-sframe-enc";
        let ciphertext = hex::decode(
            "9901234567b7412c2513a1b66dbb48841bbaf17f598751176ad847681a69c6d0b091c07018ce4adb34eb",
        )?;
        let mut sender = Sender::new(&secret, 0x123)?;
        sender.counter = 0x4567;
        assert_eq!(sender.seal(metadata, clear)?, ciphertext);
        let mut receiver = Receiver::new(&secret, 0x123)?;
        assert_eq!(receiver.open(metadata, &ciphertext)?, clear);
        assert!(receiver.open(metadata, &ciphertext).is_err());
        Ok(())
    }

    #[test]
    fn receiver_rejects_tampering_and_accepts_reordering() -> anyhow::Result<()> {
        let secret = [9; 16];
        let mut sender = Sender::new(&secret, 4)?;
        let mut receiver = Receiver::new(&secret, 4)?;
        let first = sender.seal(b"audio", b"first")?;
        let second = sender.seal(b"audio", b"second")?;
        let mut damaged = second.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(receiver.open(b"audio", &damaged).is_err());
        assert!(receiver.open(b"video", &second).is_err());
        assert_eq!(receiver.open(b"audio", &second)?, b"second");
        assert_eq!(receiver.open(b"audio", &first)?, b"first");
        assert!(receiver.open(b"audio", &first).is_err());
        assert!(Receiver::new(&[8; 16], 4)?.open(b"audio", &second).is_err());
        Ok(())
    }
}
use anyhow::{Result, anyhow, ensure};
use openmls::prelude::{GroupId, MlsGroup, OpenMlsCrypto};
use ring::{
    aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    hkdf,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

const SUITE: [u8; 2] = 4u16.to_be_bytes();
const REPLAY_WINDOW: u64 = u64::BITS as u64;

/// Product voice uses a separate MLS group for each SFU generation.
pub fn voice_group_id(channel: [u8; 16], generation: u64) -> GroupId {
    let mut hash = Sha256::new();
    hash.update(b"vox/voice/mls/v1");
    hash.update(channel);
    hash.update(generation.to_be_bytes());
    GroupId::from_slice(&hash.finalize())
}

pub struct VoiceEpoch {
    pub sender: Sender,
    pub receivers: BTreeMap<u32, Receiver>,
}

impl VoiceEpoch {
    /// Install once per epoch and keep across SDP transport reconnects.
    /// The caller must independently verify each device credential before
    /// accepting the group and replace the epoch on membership changes.
    pub fn from_mls(
        group: &MlsGroup,
        crypto: &impl OpenMlsCrypto,
        channel: [u8; 16],
        generation: u64,
    ) -> Result<Self> {
        ensure!(
            generation != 0 && group.group_id() == &voice_group_id(channel, generation),
            "MLS group is not bound to this voice generation"
        );
        let epoch = u16::try_from(group.epoch().as_u64())?;
        let secret = group
            .export_secret(crypto, "SFrame 1.0 Base Key", b"", 16)
            .map_err(|error| anyhow!("Unable to export SFrame key: {error}"))?;
        let base_key: &[u8; 16] = secret.as_ref().try_into()?;
        let own = group.own_leaf_index();
        let kid = |leaf| (u64::from(leaf) << 16) | u64::from(epoch);
        let mut receivers = BTreeMap::new();
        for member in group.members().filter(|member| member.index != own) {
            let leaf = member.index.u32();
            receivers.insert(leaf, Receiver::new(base_key, kid(leaf))?);
        }
        Ok(Self {
            sender: Sender::new(base_key, kid(own.u32()))?,
            receivers,
        })
    }
}

#[cfg(all(windows, feature = "webrtc"))]
pub struct VoiceFrameProtection(std::sync::Arc<std::sync::Mutex<Option<VoiceEpoch>>>);

#[cfg(all(windows, feature = "webrtc"))]
impl VoiceFrameProtection {
    pub fn new(epoch: VoiceEpoch) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Some(epoch))))
    }

    pub fn pending() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(None)))
    }

    pub fn replace_epoch(&self, epoch: VoiceEpoch) -> Result<()> {
        *self
            .0
            .lock()
            .map_err(|_| anyhow!("Voice key state unavailable"))? = Some(epoch);
        Ok(())
    }

    /// Call before setting the local description or enabling the audio track.
    pub fn protect_sender(&self, sender: &libwebrtc::rtp_sender::RtpSender) -> Result<()> {
        let epoch = self.0.clone();
        ensure!(
            libwebrtc::native::frame_cryptor::install_audio_sender_transform(
                sender,
                move |frame| { epoch.lock().ok()?.as_mut()?.sender.seal(b"", frame).ok() }
            ),
            "Could not install the SFrame audio sender"
        );
        Ok(())
    }

    /// Call before applying the remote description. Invalid and unrecognized
    /// payloads never reach the native decoder.
    pub fn protect_receiver(&self, receiver: &libwebrtc::rtp_receiver::RtpReceiver) -> Result<()> {
        let epoch = self.0.clone();
        ensure!(
            libwebrtc::native::frame_cryptor::install_audio_receiver_transform(
                receiver,
                move |frame| {
                    let (config, mut rest) = frame.split_first()?;
                    let kid = take_field(config >> 4, &mut rest).ok()?;
                    let leaf = u32::try_from(kid >> 16).ok()?;
                    epoch
                        .lock()
                        .ok()?
                        .as_mut()?
                        .receivers
                        .get_mut(&leaf)?
                        .open(b"", frame)
                        .ok()
                }
            ),
            "Could not install the SFrame audio receiver"
        );
        Ok(())
    }
}

struct Key {
    cipher: LessSafeKey,
    salt: Zeroizing<[u8; 12]>,
    kid: u64,
}

pub struct Sender {
    key: Key,
    counter: u64,
}

pub struct Receiver {
    key: Key,
    largest: u64,
    seen: u64,
}

impl Sender {
    /// Create the sole sender for this key ID and base key. Preserve this
    /// instance across transport reconnects, or install a fresh epoch key first.
    pub fn new(base_key: &[u8; 16], kid: u64) -> Result<Self> {
        Ok(Self {
            key: Key::new(base_key, kid)?,
            counter: 0,
        })
    }

    pub fn seal(&mut self, metadata: &[u8], clear: &[u8]) -> Result<Vec<u8>> {
        let counter = self.counter;
        self.counter = counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("SFrame counter exhausted"))?;
        let mut frame = header(self.key.kid, counter);
        let aad = associated_data(&frame, metadata);
        let mut ciphertext = clear.to_vec();
        self.key
            .cipher
            .seal_in_place_append_tag(self.key.nonce(counter), Aad::from(aad), &mut ciphertext)
            .map_err(|_| anyhow!("SFrame encryption failed"))?;
        frame.append(&mut ciphertext);
        Ok(frame)
    }
}

impl Receiver {
    pub fn new(base_key: &[u8; 16], kid: u64) -> Result<Self> {
        Ok(Self {
            key: Key::new(base_key, kid)?,
            largest: 0,
            seen: 0,
        })
    }

    pub fn open(&mut self, metadata: &[u8], frame: &[u8]) -> Result<Vec<u8>> {
        let (config, mut rest) = frame
            .split_first()
            .ok_or_else(|| anyhow!("Missing SFrame header"))?;
        let kid = take_field(config >> 4, &mut rest)?;
        let counter = take_field(config & 15, &mut rest)?;
        ensure!(kid == self.key.kid, "Unexpected SFrame key ID");
        let offset = self.largest.saturating_sub(counter);
        ensure!(offset < REPLAY_WINDOW, "SFrame counter is too old");
        ensure!(
            counter > self.largest || self.seen & (1 << offset) == 0,
            "Replayed SFrame"
        );
        let aad = associated_data(&frame[..frame.len() - rest.len()], metadata);
        let mut ciphertext = rest.to_vec();
        let len = self
            .key
            .cipher
            .open_in_place(self.key.nonce(counter), Aad::from(aad), &mut ciphertext)
            .map_err(|_| anyhow!("SFrame authentication failed"))?
            .len();
        ciphertext.truncate(len);
        // Authentication must succeed before the replay window is updated.
        if counter > self.largest {
            let advance = counter - self.largest;
            self.seen = if advance >= REPLAY_WINDOW {
                0
            } else {
                self.seen << advance
            };
            self.largest = counter;
        }
        self.seen |= 1 << (self.largest - counter);
        Ok(ciphertext)
    }
}

impl Key {
    fn new(base_key: &[u8; 16], kid: u64) -> Result<Self> {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]).extract(base_key);
        let id = kid.to_be_bytes();
        let mut encryption_key = Zeroizing::new([0; 16]);
        let mut salt = Zeroizing::new([0; 12]);
        expand(
            &prk,
            &[b"SFrame 1.0 Secret key ", &id, &SUITE],
            &mut *encryption_key,
        )?;
        expand(&prk, &[b"SFrame 1.0 Secret salt ", &id, &SUITE], &mut *salt)?;
        let cipher = LessSafeKey::new(
            UnboundKey::new(&AES_128_GCM, &*encryption_key)
                .map_err(|_| anyhow!("Invalid SFrame encryption key"))?,
        );
        Ok(Self { cipher, salt, kid })
    }

    fn nonce(&self, counter: u64) -> Nonce {
        let mut nonce = *self.salt;
        for (byte, counter) in nonce[4..].iter_mut().zip(counter.to_be_bytes()) {
            *byte ^= counter;
        }
        Nonce::assume_unique_for_key(nonce)
    }
}

fn expand(prk: &hkdf::Prk, label: &[&[u8]], out: &mut [u8]) -> Result<()> {
    struct OutputLength(usize);
    impl hkdf::KeyType for OutputLength {
        fn len(&self) -> usize {
            self.0
        }
    }
    prk.expand(label, OutputLength(out.len()))
        .and_then(|okm| okm.fill(out))
        .map_err(|_| anyhow!("SFrame key derivation failed"))
}

fn header(kid: u64, counter: u64) -> Vec<u8> {
    let mut bytes = vec![0];
    let kid = append_field(&mut bytes, kid);
    let counter = append_field(&mut bytes, counter);
    bytes[0] = kid << 4 | counter;
    bytes
}

fn append_field(out: &mut Vec<u8>, value: u64) -> u8 {
    if value < 8 {
        return value as u8;
    }
    let bytes = value.to_be_bytes();
    let start = (value.leading_zeros() / 8) as usize;
    out.extend_from_slice(&bytes[start..]);
    8 | (7 - start as u8)
}

fn take_field(field: u8, packet: &mut &[u8]) -> Result<u64> {
    if field < 8 {
        return Ok(u64::from(field));
    }
    let len = usize::from(field & 7) + 1;
    let (bytes, rest) = packet
        .split_at_checked(len)
        .ok_or_else(|| anyhow!("Truncated SFrame header"))?;
    ensure!(
        bytes[0] != 0 && (len > 1 || bytes[0] >= 8),
        "Non-canonical SFrame header"
    );
    *packet = rest;
    let mut value = [0; 8];
    value[8 - len..].copy_from_slice(bytes);
    Ok(u64::from_be_bytes(value))
}

fn associated_data(header: &[u8], metadata: &[u8]) -> Vec<u8> {
    [header, metadata].concat()
}
