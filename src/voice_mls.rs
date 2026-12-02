//! MLS membership for a single product voice channel generation.
use crate::sframe::{VoiceEpoch, voice_group_id};
use anyhow::{Context, Result, bail, ensure};
use openmls::prelude::{tls_codec::Deserialize as _, *};
use openmls_rust_crypto::OpenMlsRustCrypto;
use openmls_traits::signatures::Signer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use vox_protocol::{MAX_VOICE_MLS_PACKET, VoiceMlsPage};

const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519;
const MAX_DEVICES: usize = 3;
pub type DeviceId = [u8; 16];

#[derive(Serialize, Deserialize)]
enum Packet {
    KeyPackage(Vec<u8>),
    Add {
        commit: Vec<u8>,
        welcome: Vec<u8>,
        added: Vec<DeviceId>,
    },
}

/// Peers are provisioned from independently verified device keys. The relay's
/// participant list alone cannot make a new key trusted.
pub struct Membership {
    channel: [u8; 16],
    generation: u64,
    local: DeviceId,
    leader: DeviceId,
    verified: BTreeMap<DeviceId, [u8; 32]>,
    provider: OpenMlsRustCrypto,
    config: MlsGroupCreateConfig,
    group: Option<MlsGroup>,
    packages: BTreeMap<DeviceId, KeyPackage>,
    cursor: u64,
    exported_epoch: Option<u64>,
}

impl Membership {
    pub fn new(
        channel: [u8; 16],
        generation: u64,
        local: DeviceId,
        leader: DeviceId,
        verified: BTreeMap<DeviceId, [u8; 32]>,
        signer: &impl Signer,
    ) -> Result<(Self, Vec<u8>)> {
        ensure!(
            generation != 0 && verified.contains_key(&leader),
            "Voice leader is unverified"
        );
        let public_key = verified
            .get(&local)
            .context("Local voice device is missing")?;
        let credential = CredentialWithKey {
            credential: BasicCredential::new(local.to_vec()).into(),
            signature_key: public_key.to_vec().into(),
        };
        let provider = OpenMlsRustCrypto::default();
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(SUITE)
            .use_ratchet_tree_extension(true)
            .build();
        let (group, package) = if local == leader {
            (
                Some(MlsGroup::new_with_group_id(
                    &provider,
                    signer,
                    &config,
                    voice_group_id(channel, generation),
                    credential,
                )?),
                Vec::new(),
            )
        } else {
            let package = KeyPackage::builder().build(SUITE, &provider, signer, credential)?;
            let wire = MlsMessageOut::from(package.key_package().clone()).to_bytes()?;
            (None, wire)
        };
        let advertisement = if package.is_empty() {
            Vec::new()
        } else {
            postcard::to_allocvec(&Packet::KeyPackage(package))?
        };
        Ok((
            Self {
                channel,
                generation,
                local,
                leader,
                verified,
                provider,
                config,
                group,
                packages: BTreeMap::new(),
                cursor: 0,
                exported_epoch: None,
            },
            advertisement,
        ))
    }

    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Validate and apply a bounded page in order from the authenticated relay.
    pub fn receive(&mut self, page: &VoiceMlsPage) -> Result<()> {
        ensure!(
            page.generation == self.generation,
            "Voice generation changed"
        );
        let roster = self.roster(&page.participants)?;
        for item in &page.packets {
            ensure!(
                Some(item.sequence) == self.cursor.checked_add(1),
                "Gap in voice MLS relay"
            );
            if item.device != self.local && roster.contains(&item.device) {
                let (packet, remaining) = postcard::take_from_bytes(&item.packet)?;
                ensure!(
                    remaining.is_empty() && item.packet.len() <= MAX_VOICE_MLS_PACKET,
                    "Invalid voice MLS packet"
                );
                self.apply(item.device, packet)?;
            }
            self.cursor = item.sequence;
        }
        Ok(())
    }

    /// Stage a new member only after its signed KeyPackage was verified.
    /// The caller must acknowledge durable relay publication before merging.
    pub fn stage_add(
        &mut self,
        participants: &[DeviceId],
        signer: &impl Signer,
    ) -> Result<Option<Vec<u8>>> {
        let roster = self.roster(participants)?;
        if self.local != self.leader {
            return Ok(None);
        }
        let current = self.member_ids()?;
        ensure!(
            current.is_subset(&roster),
            "Voice membership shrank without a new generation"
        );
        let added: Vec<_> = roster.difference(&current).copied().collect();
        if added.is_empty() {
            return Ok(None);
        }
        let Some(packages) = added
            .iter()
            .map(|id| self.packages.get(id).cloned())
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let group = self
            .group
            .as_mut()
            .context("Voice leader has no MLS group")?;
        let (commit, welcome, _) = group.add_members(&self.provider, signer, &packages)?;
        let packet = postcard::to_allocvec(&Packet::Add {
            commit: commit.to_bytes()?,
            welcome: welcome.to_bytes()?,
            added,
        })?;
        ensure!(
            packet.len() <= MAX_VOICE_MLS_PACKET,
            "Voice MLS commit too large"
        );
        Ok(Some(packet))
    }

    pub fn confirm_add(&mut self) -> Result<()> {
        ensure!(
            self.local == self.leader,
            "Only the voice leader may commit"
        );
        self.group
            .as_mut()
            .context("Voice group is missing")?
            .merge_pending_commit(&self.provider)?;
        self.member_ids()?;
        Ok(())
    }

    /// Call once per epoch after the entire verified roster is present.
    pub fn export(&mut self, participants: &[DeviceId]) -> Result<Option<(u64, VoiceEpoch)>> {
        let roster = self.roster(participants)?;
        let Some(group) = &self.group else {
            return Ok(None);
        };
        let epoch = group.epoch().as_u64();
        if self.member_ids()? != roster || self.exported_epoch == Some(epoch) {
            return Ok(None);
        }
        let keys =
            VoiceEpoch::from_mls(group, self.provider.crypto(), self.channel, self.generation)?;
        self.exported_epoch = Some(epoch);
        Ok(Some((epoch, keys)))
    }

    fn apply(&mut self, device: DeviceId, packet: Packet) -> Result<()> {
        match packet {
            Packet::KeyPackage(bytes) => {
                let MlsMessageBodyIn::KeyPackage(package) =
                    MlsMessageIn::tls_deserialize_exact(&bytes)?.extract()
                else {
                    bail!("Expected a voice KeyPackage")
                };
                let package = package.validate(self.provider.crypto(), ProtocolVersion::Mls10)?;
                self.verify(
                    device,
                    package.leaf_node().credential(),
                    package.leaf_node().signature_key().as_slice(),
                )?;
                self.packages.entry(device).or_insert(package);
            }
            Packet::Add {
                commit,
                welcome,
                added,
            } => {
                ensure!(device == self.leader, "Unexpected voice MLS committer");
                if let Some(group) = &mut self.group {
                    let wire = MlsMessageIn::tls_deserialize_exact(&commit)?
                        .try_into_protocol_message()?;
                    let processed = group.process_message(&self.provider, wire)?;
                    ensure!(
                        processed.credential().serialized_content() == device,
                        "Voice MLS Commit sender differs from the leader"
                    );
                    let ProcessedMessageContent::StagedCommitMessage(staged) =
                        processed.into_content()
                    else {
                        bail!("Expected a voice MLS Commit")
                    };
                    group.merge_staged_commit(&self.provider, *staged)?;
                    self.member_ids()?;
                } else if added.contains(&self.local) {
                    let MlsMessageBodyIn::Welcome(welcome) =
                        MlsMessageIn::tls_deserialize_exact(&welcome)?.extract()
                    else {
                        bail!("Expected a voice MLS Welcome")
                    };
                    let staged = StagedWelcome::new_from_welcome(
                        &self.provider,
                        self.config.join_config(),
                        welcome,
                        None,
                    )?;
                    let sender = staged.welcome_sender()?;
                    self.verify(
                        device,
                        sender.credential(),
                        sender.signature_key().as_slice(),
                    )?;
                    let group = staged.into_group(&self.provider)?;
                    ensure!(
                        group.group_id() == &voice_group_id(self.channel, self.generation),
                        "Welcome refers to a different voice generation"
                    );
                    self.group = Some(group);
                    self.member_ids()?;
                }
            }
        }
        Ok(())
    }

    fn verify(&self, id: DeviceId, credential: &Credential, key: &[u8]) -> Result<()> {
        ensure!(
            credential.credential_type() == CredentialType::Basic
                && credential.serialized_content() == id
                && self
                    .verified
                    .get(&id)
                    .is_some_and(|expected| key == expected),
            "Voice credential differs from the independently verified device"
        );
        Ok(())
    }

    fn member_ids(&self) -> Result<BTreeSet<DeviceId>> {
        let group = self.group.as_ref().context("Voice MLS group unavailable")?;
        let mut set = BTreeSet::new();
        for member in group.members() {
            let id: DeviceId = member.credential.serialized_content().try_into()?;
            self.verify(id, &member.credential, member.signature_key.as_slice())?;
            ensure!(set.insert(id), "Duplicate voice MLS device");
        }
        ensure!(
            set.contains(&self.local) && set.contains(&self.leader),
            "Incomplete voice MLS group"
        );
        Ok(set)
    }

    fn roster(&self, participants: &[DeviceId]) -> Result<BTreeSet<DeviceId>> {
        let roster: BTreeSet<_> = participants.iter().copied().collect();
        ensure!(
            participants.len() <= MAX_DEVICES
                && roster.len() == participants.len()
                && participants.first() == Some(&self.leader)
                && roster.contains(&self.local)
                && roster.iter().all(|id| self.verified.contains_key(id)),
            "Voice roster has an unverified or missing device"
        );
        Ok(roster)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openmls_traits::signatures::SignerError;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use vox_protocol::VoiceMlsPacket;

    struct Device(Ed25519KeyPair);
    impl Signer for Device {
        fn sign(&self, payload: &[u8]) -> std::result::Result<Vec<u8>, SignerError> {
            Ok(self.0.sign(payload).as_ref().to_vec())
        }
        fn signature_scheme(&self) -> SignatureScheme {
            SignatureScheme::ED25519
        }
    }

    #[test]
    fn late_joiner_can_apply_welcome_and_existing_peer_applies_commit() -> Result<()> {
        let ids = [[1; 16], [2; 16], [3; 16]];
        let signers =
            [1u8, 2, 3].map(|i| Device(Ed25519KeyPair::from_seed_unchecked(&[i; 32]).unwrap()));
        let verified: BTreeMap<_, _> = ids
            .iter()
            .zip(&signers)
            .map(|(id, signer)| (*id, signer.0.public_key().as_ref().try_into().unwrap()))
            .collect();
        let new = |index: usize| {
            Membership::new(
                [7; 16],
                42,
                ids[index],
                ids[0],
                verified.clone(),
                &signers[index],
            )
        };
        let (mut a, _) = new(0)?;
        let (mut b, b_key) = new(1)?;
        let (mut c, c_key) = new(2)?;
        let page = |participants: &[DeviceId], packets: Vec<VoiceMlsPacket>| VoiceMlsPage {
            generation: 42,
            participants: participants.into(),
            packets,
        };
        let b_ad = VoiceMlsPacket {
            sequence: 1,
            device: ids[1],
            packet: b_key,
        };
        let fake = VoiceMlsPacket {
            device: ids[2],
            ..b_ad.clone()
        };
        assert!(a.receive(&page(&ids, vec![fake])).is_err());
        a.receive(&page(&ids[..2], vec![b_ad.clone()]))?;
        let ab_commit = VoiceMlsPacket {
            sequence: 2,
            device: ids[0],
            packet: a.stage_add(&ids[..2], &signers[0])?.context("AB commit")?,
        };
        a.confirm_add()?;
        a.receive(&page(&ids[..2], vec![ab_commit.clone()]))?;
        b.receive(&page(&ids[..2], vec![b_ad.clone(), ab_commit.clone()]))?;
        let (initial, _) = b.export(&ids[..2])?.context("AB keys")?;
        assert!(b.export(&ids[..2])?.is_none());
        assert!(b.export(&ids)?.is_none());
        let c_ad = VoiceMlsPacket {
            sequence: 3,
            device: ids[2],
            packet: c_key,
        };
        a.receive(&page(&ids, vec![c_ad.clone()]))?;
        let abc_commit = VoiceMlsPacket {
            sequence: 4,
            device: ids[0],
            packet: a.stage_add(&ids, &signers[0])?.context("ABC commit")?,
        };
        a.confirm_add()?;
        a.receive(&page(&ids, vec![abc_commit.clone()]))?;
        b.receive(&page(&ids, vec![c_ad.clone(), abc_commit.clone()]))?;
        c.receive(&page(&ids, vec![b_ad, ab_commit, c_ad, abc_commit]))?;
        let (current, mut a_keys) = a.export(&ids)?.context("leader epoch")?;
        let (b_epoch, mut b_keys) = b.export(&ids)?.context("retained epoch")?;
        let (c_epoch, mut c_keys) = c.export(&ids)?.context("joined epoch")?;
        assert_eq!((b_epoch, c_epoch), (current, current));
        assert!(current > initial);
        let frame = a_keys.sender.seal(b"", b"test")?;
        assert_eq!(
            b_keys.receivers.get_mut(&0).unwrap().open(b"", &frame)?,
            b"test"
        );
        assert_eq!(
            c_keys.receivers.get_mut(&0).unwrap().open(b"", &frame)?,
            b"test"
        );
        Ok(())
    }
}
