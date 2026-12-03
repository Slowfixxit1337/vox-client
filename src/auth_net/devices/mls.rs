use super::*;
use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::*;
use openmls_rust_crypto::OpenMlsRustCrypto;
use serde::{Deserialize, Serialize};
use vox_protocol::direct::{MAX_RELAY_PACKET, RELAY_PAGE_SIZE};
use zeroize::Zeroize;

pub(in crate::auth_net) mod group;

const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519;
const PROFILE_LIMIT: usize = 8 * 1024 * 1024;
const TEXT_LIMIT: usize = 1800;

pub(crate) struct DirectChat {
    pub ready: bool,
    pub queued: bool,
    pub messages: Vec<DirectMessage>,
    pub(crate) new_inbound: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct DirectMessage {
    pub mine: bool,
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ChatState {
    cursor: u64,
    keys: Vec<(Vec<u8>, Vec<u8>)>,
    messages: Vec<DirectMessage>,
    pending: Option<Pending>,
    published_package: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    operation: [u8; 16],
    wire: Vec<u8>,
    text: Option<String>,
}

impl Client {
    pub(crate) async fn pending_dm_notifications(
        &self,
        owner: &str,
        session: &str,
    ) -> Result<Vec<[u8; 16]>> {
        let store = self.device_store(owner)?;
        let mut notifications = Vec::new();
        for request in self.accepted_dms(session).await? {
            if !store.base.join(dm_state_file(request.id)).is_file() {
                continue;
            }
            if self
                .sync_bound_direct_chat(owner, session, &request, None, None)
                .await
                .is_ok_and(|chat| chat.new_inbound)
            {
                notifications.push(request.id);
            }
        }
        Ok(notifications)
    }

    pub(crate) async fn open_notified_dm(
        &self,
        owner: &str,
        session: &str,
        id: [u8; 16],
    ) -> Result<(DirectRequest, DirectChat)> {
        let request = self
            .accepted_dms(session)
            .await?
            .into_iter()
            .find(|request| request.id == id)
            .context("This chat is no longer available")?;
        let chat = self
            .sync_bound_direct_chat(owner, session, &request, None, None)
            .await?;
        ensure!(chat.ready, "The chat's secure session is unavailable");
        Ok((request, chat))
    }

    async fn accepted_dms(&self, session: &str) -> Result<Vec<DirectRequest>> {
        let DirectResult::Directory { requests, .. } =
            self.direct_request(session, DirectAction::List).await?
        else {
            bail!("The chat directory is unavailable");
        };
        Ok(requests
            .into_iter()
            .filter(|request| request.state == vox_protocol::direct::RequestState::Accepted)
            .collect())
    }

    pub(crate) async fn sync_direct_chat(
        &self,
        owner: &str,
        session: &str,
        request: &DirectRequest,
        text: Option<String>,
    ) -> Result<DirectChat> {
        self.sync_direct_chat_with_cache(owner, session, request, text, None)
            .await
    }

    pub(crate) async fn sync_direct_chat_with_cache(
        &self,
        owner: &str,
        session: &str,
        request: &DirectRequest,
        text: Option<String>,
        cached: Option<tokio::sync::oneshot::Sender<Vec<DirectMessage>>>,
    ) -> Result<DirectChat> {
        self.ensure_device_registered(owner, session).await?;
        self.sync_bound_direct_chat(owner, session, request, text, cached)
            .await
    }

    async fn sync_bound_direct_chat(
        &self,
        owner: &str,
        session: &str,
        request: &DirectRequest,
        text: Option<String>,
        mut cached: Option<tokio::sync::oneshot::Sender<Vec<DirectMessage>>>,
    ) -> Result<DirectChat> {
        let local = self.chat_write_lock(owner, false, request.id);
        let _local = local.lock().await;
        let own = self.bound_device_catalog(owner, session).await?;
        ensure!(
            own.entries
                .iter()
                .filter(|entry| matches!(
                    entry.state,
                    TrustState::Local
                        | TrustState::Unverified
                        | TrustState::Verified
                        | TrustState::Changed
                ))
                .count()
                == 1,
            "Direct chats currently require one active device per account"
        );
        let devices = self.peer_devices(owner, session, request, None).await?;
        let active: Vec<_> = devices
            .entries
            .iter()
            .filter(|entry| !matches!(entry.state, TrustState::Revoked | TrustState::Missing))
            .collect();
        let [peer] = active.as_slice() else {
            bail!("Direct chats currently require one active device per account");
        };
        ensure!(
            peer.state == TrustState::Verified,
            "Verify the peer's current device first"
        );
        let peer_digest = normalize_fingerprint(&peer.fingerprint)?;

        let store = self.device_store(owner)?;
        let identity = store.identity()?;
        ensure!(
            own.entries
                .iter()
                .any(|entry| entry.id == identity.id && entry.state == TrustState::Local),
            "The local key is absent from the device directory"
        );
        let name = dm_state_file(request.id);
        fs::create_dir_all(&store.base)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.base.join(format!("{name}.lock")))?;
        lock.try_lock()
            .context("This chat is already open for an update")?;
        let mut state: ChatState = store
            .read_bounded(&store.base.join(&name), b"direct-mls", PROFILE_LIMIT)?
            .map(|clear| postcard::from_bytes(&clear))
            .transpose()?
            .unwrap_or_default();
        let previous_message_count = state.messages.len();
        let provider = OpenMlsRustCrypto::default();
        provider
            .storage()
            .values
            .write()
            .map_err(|_| anyhow!("MLS storage unavailable"))?
            .extend(std::mem::take(&mut state.keys));
        let group_id = GroupId::from_slice(&request.id);
        let mut group = MlsGroup::load(provider.storage(), &group_id)?;
        if let Some(joined) = &group {
            validate_chat_members(
                joined.members(),
                &identity,
                &request.username,
                peer.id,
                peer_digest,
            )?;
        }
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(SUITE)
            .use_ratchet_tree_extension(true)
            .build();
        let leader = owner.to_ascii_lowercase() < request.username.to_ascii_lowercase();

        self.flush_direct(session, request.id, &mut state, (&store, &name, &provider))
            .await?;
        if state.pending.is_none() {
            for _ in 0..8 {
                let DirectResult::RelayPackets(packets) = self
                    .direct_request(
                        session,
                        DirectAction::RelayHistory {
                            id: request.id,
                            after: state.cursor,
                        },
                    )
                    .await?
                else {
                    bail!("Can't read this secure chat");
                };
                if let Some(cached) = cached.take()
                    && !state.messages.is_empty()
                {
                    let _ = cached.send(state.messages.clone());
                }
                let count = packets.len();
                for packet in packets {
                    ensure!(
                        Some(packet.sequence) == state.cursor.checked_add(1),
                        "Gap in secure chat history"
                    );
                    state.cursor = packet.sequence;
                    if packet.sender_device == identity.id {
                        continue;
                    }
                    ensure!(
                        packet.sender_device == peer.id,
                        "The chat's device set changed"
                    );
                    let wire = MlsMessageIn::tls_deserialize_exact(&packet.packet)?;
                    if let Some(joined) = &mut group {
                        let protocol = wire.try_into_protocol_message()?;
                        let opened = joined.process_message(&provider, protocol)?;
                        ensure!(
                            opened.credential().serialized_content() == peer.id,
                            "MLS sender differs from the verified device"
                        );
                        let ProcessedMessageContent::ApplicationMessage(message) =
                            opened.into_content()
                        else {
                            bail!("Unexpected membership change in this direct chat");
                        };
                        state.messages.push(DirectMessage {
                            mine: false,
                            text: String::from_utf8(message.into_bytes())?,
                        });
                    } else {
                        match wire.extract() {
                            MlsMessageBodyIn::KeyPackage(package) if leader => {
                                let package =
                                    package.validate(provider.crypto(), ProtocolVersion::Mls10)?;
                                validate_peer(
                                    peer_digest,
                                    &request.username,
                                    peer.id,
                                    package.leaf_node().credential(),
                                    package.leaf_node().signature_key().as_slice(),
                                )?;
                                let mut created = MlsGroup::new_with_group_id(
                                    &provider,
                                    &identity,
                                    &config,
                                    group_id.clone(),
                                    credential(&identity),
                                )?;
                                let (_, welcome, _) =
                                    created.add_members(&provider, &identity, &[package])?;
                                created.merge_pending_commit(&provider)?;
                                state.pending = Some(Pending::new(welcome, None)?);
                                group = Some(created);
                            }
                            MlsMessageBodyIn::Welcome(welcome) if !leader => {
                                let staged = StagedWelcome::new_from_welcome(
                                    &provider,
                                    config.join_config(),
                                    welcome,
                                    None,
                                )?;
                                let sender = staged.welcome_sender()?;
                                validate_peer(
                                    peer_digest,
                                    &request.username,
                                    peer.id,
                                    sender.credential(),
                                    sender.signature_key().as_slice(),
                                )?;
                                validate_chat_members(
                                    staged.members(),
                                    &identity,
                                    &request.username,
                                    peer.id,
                                    peer_digest,
                                )?;
                                let joined = staged.into_group(&provider)?;
                                ensure!(
                                    joined.group_id() == &group_id,
                                    "Welcome belongs to another chat"
                                );
                                group = Some(joined);
                            }
                            _ => bail!("Unexpected MLS message before chat setup"),
                        }
                    }
                }
                if count < RELAY_PAGE_SIZE || state.pending.is_some() {
                    break;
                }
            }
        }

        if group.is_none() && !leader && !state.published_package {
            let package =
                KeyPackage::builder().build(SUITE, &provider, &identity, credential(&identity))?;
            state.pending = Some(Pending::new(package.into(), None)?);
            state.published_package = true;
        }
        if let Some(text) = text {
            ensure!(
                !text.trim().is_empty() && text.len() <= TEXT_LIMIT,
                "Message must be 1–1800 UTF-8 bytes"
            );
            ensure!(state.pending.is_none(), "Wait for the pending message");
            let group = group
                .as_mut()
                .context("Wait for the peer to open this chat")?;
            let encrypted = group.create_message(&provider, &identity, text.as_bytes())?;
            state.pending = Some(Pending::new(encrypted, Some(text))?);
        }
        state.save(&store, &name, &provider)?;
        self.flush_direct(session, request.id, &mut state, (&store, &name, &provider))
            .await?;
        Ok(DirectChat {
            ready: group.is_some(),
            queued: state.pending.is_some(),
            new_inbound: state.messages[previous_message_count..]
                .iter()
                .any(|message| !message.mine),
            messages: state.messages,
        })
    }

    async fn flush_direct(
        &self,
        session: &str,
        chat: [u8; 16],
        state: &mut ChatState,
        (store, name, provider): (&DeviceStore, &str, &OpenMlsRustCrypto),
    ) -> Result<()> {
        let Some(pending) = &state.pending else {
            return Ok(());
        };
        let is_attachment = pending
            .text
            .as_deref()
            .and_then(crate::auth_net::Attachment::from_message)
            .is_some();
        let action = if is_attachment {
            DirectAction::RelayAttachment {
                id: chat,
                object: pending.operation,
                packet: pending.wire.clone(),
            }
        } else {
            DirectAction::Relay {
                id: chat,
                client_op_id: pending.operation,
                packet: pending.wire.clone(),
            }
        };
        let reply = self.direct_request(session, action).await;
        match reply {
            Ok(DirectResult::RelayStored { .. }) => {
                if let Some(text) = state.pending.take().and_then(|pending| pending.text) {
                    state.messages.push(DirectMessage { mine: true, text });
                }
                state.save(store, name, provider)
            }
            Ok(_) if is_attachment => {
                state.pending = None;
                state.save(store, name, provider)?;
                bail!("The server rejected the attachment");
            }
            Ok(_) => bail!("The server rejected the secure packet"),
            Err(_) => Ok(()),
        }
    }
}

fn dm_state_file(id: [u8; 16]) -> String {
    format!("dm-{}.dpapi", hex::encode(id))
}

impl ChatState {
    fn save(
        &mut self,
        store: &DeviceStore,
        name: &str,
        provider: &OpenMlsRustCrypto,
    ) -> Result<()> {
        let keys = provider
            .storage()
            .values
            .read()
            .map_err(|_| anyhow!("MLS storage unavailable"))?;
        self.keys
            .extend(keys.iter().map(|(key, value)| (key.clone(), value.clone())));
        let clear = postcard::to_allocvec(self).map(Zeroizing::new);
        for (mut key, mut value) in self.keys.drain(..) {
            key.zeroize();
            value.zeroize();
        }
        let clear = clear?;
        ensure!(
            clear.len() <= PROFILE_LIMIT - 1024,
            "Secure chat profile is full"
        );
        store.replace(name, b"direct-mls", &clear)
    }
}

impl Pending {
    fn new(message: MlsMessageOut, text: Option<String>) -> Result<Self> {
        let operation = if let Some(attachment) = text
            .as_deref()
            .and_then(crate::auth_net::Attachment::from_message)
        {
            attachment.object
        } else {
            let mut operation = [0; 16];
            SysRng
                .try_fill_bytes(&mut operation)
                .map_err(|_| anyhow!("Can't prepare secure packet"))?;
            operation
        };
        let wire = message.to_bytes()?;
        ensure!(wire.len() <= MAX_RELAY_PACKET, "Secure packet is too large");
        Ok(Self {
            operation,
            wire,
            text,
        })
    }
}

fn credential(identity: &Identity) -> CredentialWithKey {
    CredentialWithKey {
        credential: BasicCredential::new(identity.id.to_vec()).into(),
        signature_key: identity.public_key().to_vec().into(),
    }
}

fn validate_peer(
    expected: [u8; 32],
    username: &str,
    device: [u8; 16],
    credential: &Credential,
    public_key: &[u8],
) -> Result<()> {
    let public_key: &[u8; 32] = public_key.try_into()?;
    ensure!(
        credential.credential_type() == CredentialType::Basic
            && credential.serialized_content() == device
            && fingerprint(username, &device, public_key) == expected,
        "MLS credential differs from the verified device"
    );
    Ok(())
}

fn validate_chat_members(
    members: impl Iterator<Item = Member>,
    identity: &Identity,
    username: &str,
    peer: [u8; 16],
    expected: [u8; 32],
) -> Result<()> {
    let mut local = false;
    let mut remote = false;
    for member in members {
        if member.credential.serialized_content() == identity.id {
            ensure!(
                !local
                    && member.credential.credential_type() == CredentialType::Basic
                    && member.signature_key == identity.public_key(),
                "The local MLS key changed"
            );
            local = true;
        } else {
            ensure!(!remote, "Unexpected MLS group member");
            validate_peer(
                expected,
                username,
                peer,
                &member.credential,
                &member.signature_key,
            )?;
            remote = true;
        }
    }
    ensure!(local && remote, "The MLS device set changed");
    Ok(())
}
