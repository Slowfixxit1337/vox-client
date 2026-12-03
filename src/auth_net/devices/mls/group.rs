use super::*;
use std::collections::BTreeMap;
use vox_protocol::direct::{
    GROUP_PACKET_PAGE, GroupAction, GroupDevice, GroupPacket, GroupPacketBody, GroupResult,
    GroupView, MAX_GROUP_DEVICES,
};

type Id = [u8; 16];

pub(crate) struct GroupChat {
    pub view: GroupView,
    pub ready: bool,
    pub messages: Vec<DirectMessage>,
}

#[derive(Default, Serialize, Deserialize)]
struct LocalGroup {
    cursor: u64,
    keys: Vec<(Vec<u8>, Vec<u8>)>,
    package: Option<Vec<u8>>,
    pending: Option<Queued>,
    messages: Vec<DirectMessage>,
}

#[derive(Serialize, Deserialize)]
struct Queued {
    action: GroupAction,
    text: Option<String>,
}

impl Client {
    pub(crate) async fn group_request(
        &self,
        session: &str,
        action: GroupAction,
    ) -> Result<GroupResult> {
        let DirectResult::Group(result) = self
            .direct_request(session, DirectAction::Group(action))
            .await?
        else {
            bail!("The server did not return a group response");
        };
        Ok(result)
    }

    pub(crate) async fn verify_group_device(
        &self,
        owner: &str,
        session: &str,
        id: Id,
        supplied: &str,
    ) -> Result<()> {
        let view = self.open_group(session, id).await?;
        let expected = normalize_fingerprint(supplied)?;
        let device = view
            .devices
            .iter()
            .find(|device| {
                device.username != owner
                    && fingerprint(&device.username, &device.id, &device.public_key) == expected
            })
            .context("Fingerprint differs from the current group devices")?;
        self.peer_device_store(owner, &device.username)?
            .pin(device.id, &expected)
    }

    async fn open_group(&self, session: &str, id: Id) -> Result<GroupView> {
        let GroupResult::Opened(view) = self
            .group_request(session, GroupAction::Open { id })
            .await?
        else {
            bail!("The group is unavailable");
        };
        ensure!(
            view.listing.id == id && view.devices.len() <= MAX_GROUP_DEVICES,
            "Invalid group roster"
        );
        Ok(view)
    }

    pub(crate) async fn sync_group_chat(
        &self,
        owner: &str,
        session: &str,
        id: Id,
        text: Option<String>,
    ) -> Result<GroupChat> {
        self.sync_group_chat_with_cache(owner, session, id, text, None)
            .await
    }

    pub(crate) async fn sync_group_chat_with_cache(
        &self,
        owner: &str,
        session: &str,
        id: Id,
        text: Option<String>,
        cached: Option<tokio::sync::oneshot::Sender<Vec<DirectMessage>>>,
    ) -> Result<GroupChat> {
        let local = self.chat_write_lock(owner, true, id);
        let _local = local.lock().await;
        let mut view = self.open_group(session, id).await?;
        let store = self.device_store(owner)?;
        let identity = store.identity()?;
        let devices = device_map(&view)?;
        let local = devices
            .get(&identity.id)
            .context("This device is outside the current group")?;
        ensure!(
            local.username == owner && local.public_key == identity.public_key(),
            "The local group credential changed"
        );
        let owner_record = devices
            .get(&view.owner_device)
            .context("The group owner's device is unavailable")?;
        ensure!(
            owner_record.username == view.listing.owner,
            "The group owner's identity changed"
        );
        let is_owner = view.owner_device == identity.id;
        if !is_owner {
            ensure!(
                self.trusted_group_device(owner, owner_record)?,
                "Verify the group owner's device"
            );
        }

        fs::create_dir_all(&store.base)?;
        let name = format!("group-{}.dpapi", hex::encode(id));
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.base.join(format!("{name}.lock")))?;
        lock.try_lock()
            .context("This group is already open for an update")?;
        let mut state: LocalGroup = store
            .read_bounded(&store.base.join(&name), b"group-mls", PROFILE_LIMIT)?
            .map(|clear| postcard::from_bytes(&clear))
            .transpose()?
            .unwrap_or_default();
        let provider = OpenMlsRustCrypto::default();
        provider
            .storage()
            .values
            .write()
            .map_err(|_| anyhow!("MLS storage unavailable"))?
            .extend(std::mem::take(&mut state.keys));
        let group_id = GroupId::from_slice(&id);
        let mut group = MlsGroup::load(provider.storage(), &group_id)?;
        if !is_owner && group.is_some() && !view.epoch_devices.contains(&identity.id) {
            // A new invitation needs a fresh KeyPackage and a new history cursor.
            // Keep the messages already decrypted during the previous membership.
            provider
                .storage()
                .values
                .write()
                .map_err(|_| anyhow!("MLS storage unavailable"))?
                .clear();
            group = None;
            state.cursor = 0;
            state.pending = None;
            state.package = None;
        }
        if let Some(cached) = cached
            && !state.messages.is_empty()
        {
            let _ = cached.send(state.messages.clone());
        }
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(SUITE)
            .use_ratchet_tree_extension(true)
            .build();
        if state.pending.is_some() {
            self.flush_group(
                session, id, &store, &name, &provider, &mut state, &mut group,
            )
            .await?;
            view = self.open_group(session, id).await?;
        }
        if state.pending.is_none() {
            self.receive_group(
                session, &view, &provider, &config, &identity, &mut group, &mut state,
            )
            .await?;
        }

        if group.is_none() && !is_owner && !view.epoch_devices.contains(&identity.id) {
            if state.package.is_none() {
                let package = KeyPackage::builder().build(
                    SUITE,
                    &provider,
                    &identity,
                    credential(&identity),
                )?;
                state.package = Some(MlsMessageOut::from(package).to_bytes()?);
                state.save(&store, &name, &provider)?;
            }
            let packet = state.package.clone().context("Missing MLS key package")?;
            ensure!(
                matches!(
                    self.group_request(session, GroupAction::PublishPackage { id, packet })
                        .await?,
                    GroupResult::Updated
                ),
                "The group could not register this device"
            );
        }

        if is_owner && view.frozen && state.pending.is_none() {
            ensure!(
                group.is_some() || view.epoch == 0,
                "The local MLS group state is missing"
            );
            let group = match &mut group {
                Some(group) => group,
                None => group.insert(MlsGroup::new_with_group_id(
                    &provider,
                    &identity,
                    &config,
                    group_id,
                    credential(&identity),
                )?),
            };
            if let Some(action) = self
                .prepare_group_commit(owner, session, &view, &provider, &identity, group)
                .await?
            {
                state.pending = Some(Queued { action, text: None });
                state.save(&store, &name, &provider)?;
                let mut group = Some(group);
                self.flush_group_borrowed(
                    session, &store, &name, &provider, &mut state, &mut group,
                )
                .await?;
                view = self.open_group(session, id).await?;
            }
        }

        let ready = state.pending.is_none()
            && !view.frozen
            && group.as_ref().is_some_and(|group| {
                group.epoch().as_u64() == view.epoch && validate_group_roster(group, &view).is_ok()
            });
        if let Some(text) = text {
            ensure!(
                ready && !text.trim().is_empty() && text.len() <= TEXT_LIMIT,
                "Wait for the current secure epoch"
            );
            let attachment = crate::auth_net::Attachment::from_message(&text);
            ensure!(
                attachment
                    .as_ref()
                    .is_none_or(|file| file.epoch == view.epoch),
                "The group epoch changed during upload"
            );
            let group = group.as_mut().context("Missing local MLS group")?;
            let packet = group
                .create_message(&provider, &identity, text.as_bytes())?
                .to_bytes()?;
            state.pending = Some(Queued {
                action: if let Some(attachment) = attachment {
                    GroupAction::SendAttachment {
                        id,
                        object: attachment.object,
                        epoch: view.epoch,
                        packet,
                    }
                } else {
                    GroupAction::Send {
                        id,
                        operation: operation()?,
                        epoch: view.epoch,
                        packet,
                    }
                },
                text: Some(text),
            });
        }
        state.save(&store, &name, &provider)?;
        self.flush_group(
            session, id, &store, &name, &provider, &mut state, &mut group,
        )
        .await?;
        Ok(GroupChat {
            view,
            ready: ready && state.pending.is_none(),
            messages: state.messages,
        })
    }

    fn trusted_group_device(&self, owner: &str, device: &GroupDevice) -> Result<bool> {
        let expected = fingerprint(&device.username, &device.id, &device.public_key);
        Ok(self
            .peer_device_store(owner, &device.username)?
            .read_pin(device.id)?
            == Some(expected))
    }

    async fn receive_group(
        &self,
        session: &str,
        view: &GroupView,
        provider: &OpenMlsRustCrypto,
        config: &MlsGroupCreateConfig,
        identity: &Identity,
        group: &mut Option<MlsGroup>,
        state: &mut LocalGroup,
    ) -> Result<()> {
        for _ in 0..8 {
            let GroupResult::Packets(packets) = self
                .group_request(
                    session,
                    GroupAction::History {
                        id: view.listing.id,
                        after: state.cursor,
                    },
                )
                .await?
            else {
                bail!("The group history is unavailable");
            };
            let count = packets.len();
            for packet in packets {
                ensure!(
                    state.cursor == 0 || Some(packet.sequence) == state.cursor.checked_add(1),
                    "Gap in group history"
                );
                state.cursor = packet.sequence;
                if packet.device != identity.id {
                    receive_packet(view, provider, config, identity, group, state, packet)?;
                }
            }
            if count < GROUP_PACKET_PAGE {
                break;
            }
        }
        Ok(())
    }

    async fn prepare_group_commit(
        &self,
        owner: &str,
        session: &str,
        view: &GroupView,
        provider: &OpenMlsRustCrypto,
        identity: &Identity,
        group: &mut MlsGroup,
    ) -> Result<Option<GroupAction>> {
        ensure!(
            group.epoch().as_u64() == view.epoch,
            "The local MLS epoch is behind the server"
        );
        let desired = device_map(view)?;
        let mut remove = Vec::new();
        let mut existing = Vec::new();
        for member in group.members() {
            let id: Id = member.credential.serialized_content().try_into()?;
            if let Some(device) = desired.get(&id) {
                validate_device(&member.credential, &member.signature_key, device)?;
                existing.push(id);
            } else {
                remove.push(member.index);
            }
        }
        let mut packages = Vec::new();
        for (id, device) in desired.iter().filter(|(id, _)| !existing.contains(id)) {
            if !self.trusted_group_device(owner, device)? {
                return Ok(None);
            }
            let GroupResult::Package(Some(bytes)) = self
                .group_request(
                    session,
                    GroupAction::Package {
                        id: view.listing.id,
                        device: *id,
                    },
                )
                .await?
            else {
                return Ok(None);
            };
            let MlsMessageBodyIn::KeyPackage(incoming) =
                MlsMessageIn::tls_deserialize_exact(&bytes)?.extract()
            else {
                bail!("Expected a Group KeyPackage");
            };
            let package = incoming.validate(provider.crypto(), ProtocolVersion::Mls10)?;
            validate_device(
                package.leaf_node().credential(),
                package.leaf_node().signature_key().as_slice(),
                device,
            )?;
            packages.push(package);
        }
        let (commit, welcome) = match (remove.is_empty(), packages.is_empty()) {
            (true, false) => {
                let (commit, welcome, _) = group.add_members(provider, identity, &packages)?;
                (commit, Some(welcome))
            }
            (false, true) => {
                let (commit, welcome, _) = group.remove_members(provider, identity, &remove)?;
                (commit, welcome)
            }
            (false, false) => {
                let result = group.swap_members(provider, identity, &remove, &packages)?;
                (result.commit, Some(result.welcome))
            }
            (true, true) => {
                let commit = group
                    .self_update(provider, identity, LeafNodeParameters::default())?
                    .into_commit();
                (commit, None)
            }
        };
        Ok(Some(GroupAction::Commit {
            id: view.listing.id,
            operation: operation()?,
            revision: view.revision,
            epoch: view.epoch,
            devices: desired.into_keys().collect(),
            commit: commit.to_bytes()?,
            welcome: welcome.map(|message| message.to_bytes()).transpose()?,
        }))
    }

    async fn flush_group(
        &self,
        session: &str,
        _: Id,
        store: &DeviceStore,
        name: &str,
        provider: &OpenMlsRustCrypto,
        state: &mut LocalGroup,
        group: &mut Option<MlsGroup>,
    ) -> Result<()> {
        self.flush_group_borrowed(session, store, name, provider, state, &mut group.as_mut())
            .await
    }

    async fn flush_group_borrowed(
        &self,
        session: &str,
        store: &DeviceStore,
        name: &str,
        provider: &OpenMlsRustCrypto,
        state: &mut LocalGroup,
        group: &mut Option<&mut MlsGroup>,
    ) -> Result<()> {
        let Some(pending) = &state.pending else {
            return Ok(());
        };
        let commit = matches!(pending.action, GroupAction::Commit { .. });
        let result = self.group_request(session, pending.action.clone()).await;
        let Ok(result) = result else {
            return Ok(());
        };
        match result {
            GroupResult::Stored { .. } => {
                if commit {
                    group
                        .as_mut()
                        .context("Missing staged MLS group")?
                        .merge_pending_commit(provider)?;
                }
                if let Some(text) = state.pending.take().and_then(|pending| pending.text) {
                    state.messages.push(DirectMessage { mine: true, text });
                }
            }
            GroupResult::RekeyRequired => {
                if commit {
                    group
                        .as_mut()
                        .context("Missing staged MLS group")?
                        .clear_pending_commit(provider.storage())?;
                }
                state.pending = None;
                state.save(store, name, provider)?;
                bail!("Group membership changed. Refresh before retrying.");
            }
            GroupResult::Rejected(_)
                if matches!(pending.action, GroupAction::SendAttachment { .. }) =>
            {
                state.pending = None;
                state.save(store, name, provider)?;
                bail!("The server rejected the attachment");
            }
            _ => bail!("The server denied the group packet"),
        }
        state.save(store, name, provider)
    }
}

fn receive_packet(
    view: &GroupView,
    provider: &OpenMlsRustCrypto,
    config: &MlsGroupCreateConfig,
    identity: &Identity,
    group: &mut Option<MlsGroup>,
    state: &mut LocalGroup,
    packet: GroupPacket,
) -> Result<()> {
    match (packet.body, group.as_mut()) {
        (
            GroupPacketBody::Commit {
                welcome: Some(bytes),
                ..
            },
            None,
        ) => {
            ensure!(
                packet.device == view.owner_device,
                "Only the owner can commit a group epoch"
            );
            let MlsMessageBodyIn::Welcome(welcome) =
                MlsMessageIn::tls_deserialize_exact(&bytes)?.extract()
            else {
                bail!("Expected an MLS Welcome");
            };
            let staged =
                StagedWelcome::new_from_welcome(provider, config.join_config(), welcome, None)?;
            let sender = staged.welcome_sender()?;
            let owner = view
                .devices
                .iter()
                .find(|device| device.id == view.owner_device)
                .context("The group owner is missing")?;
            validate_device(
                sender.credential(),
                sender.signature_key().as_slice(),
                owner,
            )?;
            let joined = staged.into_group(provider)?;
            ensure!(
                joined.group_id().as_slice() == view.listing.id
                    && joined.epoch().as_u64() == packet.epoch,
                "The Welcome refers to a different group or epoch"
            );
            ensure!(
                joined
                    .members()
                    .any(
                        |member| member.credential.serialized_content() == identity.id
                            && member.signature_key == identity.public_key()
                    ),
                "Local credential missing from the Welcome"
            );
            *group = Some(joined);
            state.package = None;
        }
        (GroupPacketBody::Commit { commit, .. }, Some(group)) => {
            ensure!(
                packet.device == view.owner_device,
                "Only the owner can commit a group epoch"
            );
            let decoded =
                MlsMessageIn::tls_deserialize_exact(&commit)?.try_into_protocol_message()?;
            let processed = group.process_message(provider, decoded)?;
            ensure!(
                processed.credential().serialized_content() == view.owner_device,
                "Commit sender mismatch"
            );
            let ProcessedMessageContent::StagedCommitMessage(staged) = processed.into_content()
            else {
                bail!("Expected an MLS Commit");
            };
            group.merge_staged_commit(provider, *staged)?;
            ensure!(
                group.epoch().as_u64() == packet.epoch && group.is_active(),
                "This device left the group"
            );
        }
        (GroupPacketBody::Application(bytes), Some(group)) => {
            let decoded =
                MlsMessageIn::tls_deserialize_exact(&bytes)?.try_into_protocol_message()?;
            let processed = group.process_message(provider, decoded)?;
            ensure!(
                processed.credential().serialized_content() == packet.device,
                "Group message sender mismatch"
            );
            let ProcessedMessageContent::ApplicationMessage(message) = processed.into_content()
            else {
                bail!("Expected an MLS application message");
            };
            state.messages.push(DirectMessage {
                mine: false,
                text: String::from_utf8(message.into_bytes())?,
            });
        }
        _ => bail!("Group key state is unavailable"),
    }
    Ok(())
}

fn device_map(view: &GroupView) -> Result<BTreeMap<Id, &GroupDevice>> {
    let devices: BTreeMap<_, _> = view
        .devices
        .iter()
        .map(|device| (device.id, device))
        .collect();
    ensure!(
        devices.len() == view.devices.len(),
        "Duplicate group device"
    );
    Ok(devices)
}

fn validate_group_roster(group: &MlsGroup, view: &GroupView) -> Result<()> {
    let mut desired = device_map(view)?;
    for member in group.members() {
        let id: Id = member.credential.serialized_content().try_into()?;
        let device = desired.remove(&id).context("Unexpected group member")?;
        validate_device(&member.credential, &member.signature_key, device)?;
    }
    ensure!(desired.is_empty(), "A current group device is missing");
    Ok(())
}

fn validate_device(credential: &Credential, key: &[u8], device: &GroupDevice) -> Result<()> {
    ensure!(
        credential.credential_type() == CredentialType::Basic
            && credential.serialized_content() == device.id
            && key == device.public_key,
        "Group credential differs from the current device key"
    );
    Ok(())
}

fn operation() -> Result<Id> {
    let mut id = [0; 16];
    SysRng
        .try_fill_bytes(&mut id)
        .map_err(|_| anyhow!("Can't prepare secure packet"))?;
    Ok(id)
}

impl LocalGroup {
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
            "Group chat profile is full"
        );
        store.replace(name, b"group-mls", &clear)
    }
}
