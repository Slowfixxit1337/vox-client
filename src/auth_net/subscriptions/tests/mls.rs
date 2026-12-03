use super::*;
use crate::auth_net::{Attachment, devices::Identity};
use anyhow::ensure;
use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::*;
use openmls_rust_crypto::OpenMlsRustCrypto;
use vox_protocol::direct::{ATTACHMENT_BLOCK, AttachmentScope, GroupAction, GroupResult};
use vox_protocol::direct::{Decision, DirectAction as Action, DirectResult as Reply, DmPolicy};

const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519;

#[tokio::test]
#[ignore = "requires VOX_DESKTOP_FIXTURE and a fresh loopback VOX_DESKTOP_BOUND API"]
async fn prepare_desktop_chat_fixture() -> anyhow::Result<()> {
    let root = PathBuf::from(std::env::var("VOX_DESKTOP_FIXTURE")?);
    let bound: SocketAddr = std::env::var("VOX_DESKTOP_BOUND")?.parse()?;
    ensure!(
        bound.ip().is_loopback(),
        "Only a loopback fixture is supported"
    );
    let alice = client_at(&root, bound, "profile-a")?;
    let bob = client_at(&root, bound, "profile-b")?;
    let a = register(&alice, "Alice", &root.join("mail")).await?;
    let b = register(&bob, "Bob", &root.join("mail")).await?;
    let a_devices = alice.device_catalog("Alice", &a).await?;
    let b_devices = bob.device_catalog("Bob", &b).await?;
    bob.direct_request(&b, Action::SetPolicy(DmPolicy::AllowRequests))
        .await?;
    let request = Action::Request {
        username: "Bob".into(),
        client_op_id: [1; 16],
    };
    let Reply::Updated(pending) = alice.direct_request(&a, request.clone()).await? else {
        anyhow::bail!("missing request");
    };
    let Reply::Updated(b_request) = bob
        .direct_request(
            &b,
            Action::Resolve {
                id: pending.id,
                decision: Decision::Accept,
            },
        )
        .await?
    else {
        anyhow::bail!("missing accepted request");
    };
    let Reply::Updated(a_request) = alice.direct_request(&a, request).await? else {
        anyhow::bail!("missing accepted request");
    };
    alice
        .peer_devices(
            "Alice",
            &a,
            &a_request,
            Some(&b_devices.entries[0].fingerprint),
        )
        .await?;
    bob.peer_devices(
        "Bob",
        &b,
        &b_request,
        Some(&a_devices.entries[0].fingerprint),
    )
    .await?;
    bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    alice
        .sync_direct_chat("Alice", &a, &a_request, None)
        .await?;
    bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    alice
        .sync_direct_chat(
            "Alice",
            &a,
            &a_request,
            Some("**Desktop direct Markdown** and `inline code`".into()),
        )
        .await?;
    bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    let GroupResult::Opened(group) = alice
        .group_request(
            &a,
            GroupAction::Create {
                title: "Desktop acceptance".into(),
                operation: [2; 16],
            },
        )
        .await?
    else {
        anyhow::bail!("missing group");
    };
    let id = group.listing.id;
    alice
        .group_request(
            &a,
            GroupAction::Invite {
                id,
                username: "Bob".into(),
            },
        )
        .await?;
    bob.group_request(&b, GroupAction::Answer { id, accept: true })
        .await?;
    alice
        .verify_group_device("Alice", &a, id, &b_devices.entries[0].fingerprint)
        .await?;
    bob.verify_group_device("Bob", &b, id, &a_devices.entries[0].fingerprint)
        .await?;
    bob.sync_group_chat("Bob", &b, id, None).await?;
    alice
        .sync_group_chat(
            "Alice",
            &a,
            id,
            Some("**Desktop group Markdown** and `inline code`".into()),
        )
        .await?;
    bob.sync_group_chat("Bob", &b, id, None).await?;
    fs::write(root.join("lab-audio.wav"), wav_fixture())?;
    fs::write(
        root.join("lab-photo.png"),
        hex::decode(concat!(
            "89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c02",
            "0000000b4944415478da6364f80f00010501012718e3660000000049454e44ae426082",
        ))?,
    )?;
    alice.remember_session(&a)?;
    bob.remember_session(&b)?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_group_chat_rekeys_and_reinvites() -> anyhow::Result<()> {
    let (root, binary, bound, mut api) = fixture().await?;
    let alice = client_at(root.path(), bound, "group-alice")?;
    let bob = client_at(root.path(), bound, "group-bob")?;
    let carol = client_at(root.path(), bound, "group-carol")?;
    let mail = root.path().join("mail");
    let a = register(&alice, "Alice", &mail).await?;
    let b = register(&bob, "Bob", &mail).await?;
    let c = register(&carol, "Carol", &mail).await?;
    let alice_devices = alice.device_catalog("Alice", &a).await?;
    let GroupResult::Opened(created) = alice
        .group_request(
            &a,
            GroupAction::Create {
                title: "Test group".into(),
                operation: [1; 16],
            },
        )
        .await?
    else {
        anyhow::bail!("group creation failed");
    };
    let id = created.listing.id;
    let scope = AttachmentScope::Group(id);
    let wave = wav_fixture();
    let audio_path = root.path().join("group-sample.wav");
    fs::write(&audio_path, &wave)?;
    let mut group_file = None;
    for (index, (client, username, session)) in [(&bob, "Bob", &b), (&carol, "Carol", &c)]
        .into_iter()
        .enumerate()
    {
        let devices = client.device_catalog(username, session).await?;
        client
            .direct_request(session, Action::SetPolicy(DmPolicy::AllowRequests))
            .await?;
        let Reply::Updated(request) = alice
            .direct_request(
                &a,
                Action::Request {
                    username: username.into(),
                    client_op_id: [index as u8 + 2; 16],
                },
            )
            .await?
        else {
            anyhow::bail!("chat request failed for {username}");
        };
        assert!(matches!(
            client
                .direct_request(
                    session,
                    Action::Resolve {
                        id: request.id,
                        decision: Decision::Accept,
                    }
                )
                .await?,
            Reply::Updated(_)
        ));
        assert_eq!(
            alice
                .group_request(
                    &a,
                    GroupAction::Invite {
                        id,
                        username: username.into()
                    }
                )
                .await?,
            GroupResult::Updated
        );
        assert!(matches!(
            client
                .group_request(session, GroupAction::Open { id })
                .await?,
            GroupResult::Rejected(_)
        ));
        assert_eq!(
            client
                .group_request(session, GroupAction::Answer { id, accept: true })
                .await?,
            GroupResult::Updated
        );
        client
            .verify_group_device(username, session, id, &alice_devices.entries[0].fingerprint)
            .await?;
        alice
            .verify_group_device("Alice", &a, id, &devices.entries[0].fingerprint)
            .await?;
        assert!(
            !client
                .sync_group_chat(username, session, id, None)
                .await?
                .ready
        );
        let committed = alice.sync_group_chat("Alice", &a, id, None).await?;
        assert!(committed.ready);
        assert_eq!(committed.view.epoch, created.epoch + index as u64 + 1);
        let joined = client.sync_group_chat(username, session, id, None).await?;
        assert!(joined.ready && joined.messages.is_empty());
        let text = format!("welcome, {username}");
        assert!(
            alice
                .sync_group_chat("Alice", &a, id, Some(text.clone()))
                .await?
                .ready
        );
        let received = client.sync_group_chat(username, session, id, None).await?;
        assert_eq!(received.messages.len(), 1);
        assert_eq!(received.messages[0].text, text);
        if username == "Bob" {
            let file = alice
                .upload_attachment(&a, scope, committed.view.epoch, &audio_path)
                .await?;
            assert!(
                bob.download_attachment(&b, scope, &file, &root.path().join("before-publish.wav"))
                    .await
                    .is_err()
            );
            assert!(
                alice
                    .sync_group_chat("Alice", &a, id, Some(file.message()?))
                    .await?
                    .ready
            );
            let opened = bob.sync_group_chat("Bob", &b, id, None).await?;
            let attachment = Attachment::from_message(
                &opened
                    .messages
                    .last()
                    .context("missing attachment message")?
                    .text,
            )
            .context("missing file descriptor")?;
            assert_eq!(attachment.name, "group-sample.wav");
            let destination = root.path().join("received.wav");
            bob.download_attachment(&b, scope, &attachment, &destination)
                .await?;
            assert_eq!(fs::read(destination)?, wave);
            let blob = root
                .path()
                .join("accounts.sqlite.attachments")
                .join(format!("{}-0", hex::encode(attachment.object)));
            let mut ciphertext = fs::read(&blob)?;
            assert_ne!(ciphertext[..ATTACHMENT_BLOCK], wave[..ATTACHMENT_BLOCK]);
            ciphertext[0] ^= 1;
            fs::write(&blob, &ciphertext)?;
            let tampered_path = root.path().join("tampered.wav");
            assert!(
                bob.download_attachment(&b, scope, &attachment, &tampered_path)
                    .await
                    .is_err()
            );
            assert!(!tampered_path.exists());
            ciphertext[0] ^= 1;
            fs::write(&blob, &ciphertext)?;
            group_file = Some(attachment);
        } else {
            let file = group_file.as_ref().context("missing fixture attachment")?;
            assert!(
                carol
                    .download_attachment(&c, scope, file, &root.path().join("prejoin.wav"))
                    .await
                    .is_err()
            );
        }
    }

    let previous = bob
        .sync_group_chat("Bob", &b, id, Some("from Bob".into()))
        .await?;
    assert!(previous.ready);
    assert_eq!(
        alice
            .sync_group_chat("Alice", &a, id, None)
            .await?
            .messages
            .last()
            .unwrap()
            .text,
        "from Bob"
    );
    assert_eq!(
        alice
            .group_request(
                &a,
                GroupAction::Remove {
                    id,
                    username: "Bob".into()
                }
            )
            .await?,
        GroupResult::Updated
    );
    assert!(matches!(
        bob.group_request(&b, GroupAction::History { id, after: 0 })
            .await?,
        GroupResult::Rejected(_)
    ));
    assert!(matches!(
        bob.group_request(
            &b,
            GroupAction::Send {
                id,
                epoch: previous.view.epoch,
                operation: [4; 16],
                packet: vec![1],
            }
        )
        .await?,
        GroupResult::Rejected(_)
    ));
    assert!(
        bob.sync_group_chat("Bob", &b, id, Some("must fail".into()))
            .await
            .is_err()
    );
    let file = group_file.context("missing group file")?;
    assert!(
        bob.download_attachment(&b, scope, &file, &root.path().join("removed.wav"))
            .await
            .is_err()
    );
    let invite_bob = GroupAction::Invite {
        id,
        username: "Bob".into(),
    };
    let accept_bob = GroupAction::Answer { id, accept: true };
    assert_eq!(
        alice.group_request(&a, invite_bob).await?,
        GroupResult::Updated
    );
    assert_eq!(
        bob.group_request(&b, accept_bob.clone()).await?,
        GroupResult::RekeyRequired
    );
    let rekeyed = alice
        .sync_group_chat("Alice", &a, id, Some("while Bob is absent".into()))
        .await?;
    assert!(rekeyed.ready);
    assert_eq!(rekeyed.view.epoch, previous.view.epoch + 1);
    let orphan = root
        .path()
        .join("accounts.sqlite.attachments")
        .join(format!("{}-0", hex::encode([0; 16])));
    fs::write(&orphan, b"synthetic untracked block")?;
    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    assert!(
        !orphan.exists(),
        "API restart should reclaim untracked blocks"
    );
    let carol = client_at(root.path(), bound, "group-carol")?;
    let restored = carol.sync_group_chat("Carol", &c, id, None).await?;
    assert!(restored.ready);
    assert_eq!(
        restored.messages.last().unwrap().text,
        "while Bob is absent"
    );

    assert_eq!(
        bob.group_request(&b, accept_bob).await?,
        GroupResult::Updated
    );
    assert!(!bob.sync_group_chat("Bob", &b, id, None).await?.ready);
    let rejoined = alice
        .sync_group_chat("Alice", &a, id, Some("welcome back".into()))
        .await?;
    assert!(rejoined.ready);
    assert_eq!(rejoined.view.epoch, rekeyed.view.epoch + 1);
    let received = bob.sync_group_chat("Bob", &b, id, None).await?;
    assert!(received.ready);
    assert!(
        bob.download_attachment(
            &b,
            scope,
            &file,
            &root.path().join("previous-membership.wav")
        )
        .await
        .is_err()
    );
    assert_eq!(received.messages.last().unwrap().text, "welcome back");
    assert!(
        received
            .messages
            .iter()
            .all(|message| message.text != "while Bob is absent")
    );
    Ok(())
}

fn wav_fixture() -> Vec<u8> {
    let size = ATTACHMENT_BLOCK as u32 + 8;
    let mut audio = Vec::new();
    audio.extend(b"RIFF");
    audio.extend((size + 36).to_le_bytes());
    audio.extend(b"WAVEfmt ");
    audio.extend(16_u32.to_le_bytes());
    audio.extend(1_u16.to_le_bytes());
    audio.extend(1_u16.to_le_bytes());
    audio.extend(8000_u32.to_le_bytes());
    audio.extend(8000_u32.to_le_bytes());
    audio.extend(1_u16.to_le_bytes());
    audio.extend(8_u16.to_le_bytes());
    audio.extend(b"data");
    audio.extend(size.to_le_bytes());
    audio.resize(audio.len() + size as usize, 128);
    audio
}

fn credential(identity: &Identity) -> CredentialWithKey {
    CredentialWithKey {
        credential: BasicCredential::new(identity.id.to_vec()).into(),
        signature_key: identity.public_key().to_vec().into(),
    }
}

async fn relay(
    client: &Client,
    session: &str,
    chat: [u8; 16],
    operation: u8,
    message: &MlsMessageOut,
) -> anyhow::Result<()> {
    let reply = client
        .direct_request(
            session,
            Action::Relay {
                id: chat,
                client_op_id: [operation; 16],
                packet: message.to_bytes()?,
            },
        )
        .await?;
    ensure!(
        matches!(reply, Reply::RelayStored { .. }),
        "MLS message was rejected"
    );
    Ok(())
}

async fn received(
    client: &Client,
    session: &str,
    chat: [u8; 16],
    after: u64,
    sender: [u8; 16],
) -> anyhow::Result<(u64, MlsMessageIn)> {
    let Reply::RelayPackets(packets) = client
        .direct_request(session, Action::RelayHistory { id: chat, after })
        .await?
    else {
        anyhow::bail!("MLS relay history was rejected");
    };
    let [packet] = packets.as_slice() else {
        anyhow::bail!("expected one MLS packet");
    };
    ensure!(packet.sender_device == sender, "unexpected relay device");
    Ok((
        packet.sequence,
        MlsMessageIn::tls_deserialize_exact(&packet.packet)?,
    ))
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_openmls_two_verified_devices_exchange_ciphertext() -> anyhow::Result<()> {
    let (root, _, bound, _api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice-mls")?;
    let bob = client_at(root.path(), bound, "bob-mls")?;
    let mail = root.path().join("mail");
    let a = register(&alice, "Alice", &mail).await?;
    let b = register(&bob, "Bob", &mail).await?;
    let a_devices = alice.device_catalog("Alice", &a).await?;
    let b_devices = bob.device_catalog("Bob", &b).await?;
    let a_identity = alice.device_store("Alice")?.identity()?;
    let b_identity = bob.device_store("Bob")?.identity()?;
    let allow = bob
        .direct_request(&b, Action::SetPolicy(DmPolicy::AllowRequests))
        .await?;
    assert_eq!(allow, Reply::PolicySet);
    let request = Action::Request {
        username: "Bob".into(),
        client_op_id: [1; 16],
    };
    let Reply::Updated(pending) = alice.direct_request(&a, request.clone()).await? else {
        anyhow::bail!("chat request was rejected");
    };
    let chat = pending.id;
    let Reply::Updated(b_request) = bob
        .direct_request(
            &b,
            Action::Resolve {
                id: chat,
                decision: Decision::Accept,
            },
        )
        .await?
    else {
        anyhow::bail!("chat request could not be accepted");
    };
    let Reply::Updated(a_request) = alice.direct_request(&a, request).await? else {
        anyhow::bail!("accepted chat request is missing");
    };
    let a_peer = alice
        .peer_devices(
            "Alice",
            &a,
            &a_request,
            Some(&b_devices.entries[0].fingerprint),
        )
        .await?;
    let b_peer = bob
        .peer_devices(
            "Bob",
            &b,
            &b_request,
            Some(&a_devices.entries[0].fingerprint),
        )
        .await?;
    assert_eq!(a_peer.entries[0].state, TrustState::Verified);
    assert_eq!(b_peer.entries[0].state, TrustState::Verified);

    let a_provider = OpenMlsRustCrypto::default();
    let b_provider = OpenMlsRustCrypto::default();
    let package =
        KeyPackage::builder().build(SUITE, &b_provider, &b_identity, credential(&b_identity))?;
    relay(&bob, &b, chat, 2, &package.into()).await?;
    let (package_seq, package) = received(&alice, &a, chat, 0, b_identity.id).await?;
    let MlsMessageBodyIn::KeyPackage(package) = package.extract() else {
        anyhow::bail!("expected an MLS KeyPackage");
    };
    let package = package.validate(a_provider.crypto(), ProtocolVersion::Mls10)?;
    let leaf = package.leaf_node();
    assert_eq!(leaf.credential().serialized_content(), b_identity.id);
    assert_eq!(leaf.signature_key().as_slice(), b_identity.public_key());

    let group_id = GroupId::from_slice(&chat);
    let config = MlsGroupCreateConfig::builder()
        .ciphersuite(SUITE)
        .use_ratchet_tree_extension(true)
        .build();
    let mut a_group = MlsGroup::new_with_group_id(
        &a_provider,
        &a_identity,
        &config,
        group_id.clone(),
        credential(&a_identity),
    )?;
    let (_, welcome, _) = a_group.add_members(&a_provider, &a_identity, &[package])?;
    relay(&alice, &a, chat, 3, &welcome).await?;
    a_group.merge_pending_commit(&a_provider)?;

    let (welcome_seq, welcome) = received(&bob, &b, chat, package_seq, a_identity.id).await?;
    let MlsMessageBodyIn::Welcome(welcome) = welcome.extract() else {
        anyhow::bail!("expected an MLS Welcome");
    };
    let staged = StagedWelcome::new_from_welcome(&b_provider, config.join_config(), welcome, None)?;
    let sender = staged.welcome_sender()?;
    assert_eq!(sender.credential().serialized_content(), a_identity.id);
    assert_eq!(sender.signature_key().as_slice(), a_identity.public_key());
    let mut b_group = staged.into_group(&b_provider)?;
    assert_eq!(b_group.group_id(), &group_id);
    assert_eq!(b_group.epoch(), a_group.epoch());

    let cleartext = b"Vox Stage 3 OpenMLS acceptance message";
    let ciphertext = a_group.create_message(&a_provider, &a_identity, cleartext)?;
    assert!(
        !ciphertext
            .to_bytes()?
            .windows(cleartext.len())
            .any(|window| window == cleartext)
    );
    relay(&alice, &a, chat, 4, &ciphertext).await?;
    relay(&alice, &a, chat, 4, &ciphertext).await?;
    let (message_seq, message) = received(&bob, &b, chat, welcome_seq, a_identity.id).await?;
    let protocol = message.try_into_protocol_message()?;
    let processed = b_group.process_message(&b_provider, protocol.clone())?;
    assert_eq!(processed.credential().serialized_content(), a_identity.id);
    let ProcessedMessageContent::ApplicationMessage(application) = processed.into_content() else {
        anyhow::bail!("expected an MLS application message");
    };
    assert_eq!(application.into_bytes(), cleartext);
    assert!(b_group.process_message(&b_provider, protocol).is_err());

    let second = client_at(root.path(), bound, "bob-mls-second")?;
    let b2 = sign_in(&second, "Bob").await?;
    let second_devices = second.device_catalog("Bob", &b2).await?;
    let second_device = second_devices
        .entries
        .iter()
        .find(|entry| entry.state == TrustState::Local)
        .context("missing local device")?;
    let verified = alice
        .peer_devices("Alice", &a, &a_request, Some(&second_device.fingerprint))
        .await?;
    assert!(
        verified
            .entries
            .iter()
            .any(|entry| entry.id == second_device.id && entry.state == TrustState::Verified)
    );
    second
        .peer_devices(
            "Bob",
            &b2,
            &b_request,
            Some(&a_devices.entries[0].fingerprint),
        )
        .await?;
    let second_provider = OpenMlsRustCrypto::default();
    let second_identity = second.device_store("Bob")?.identity()?;
    let key_package = KeyPackage::builder().build(
        SUITE,
        &second_provider,
        &second_identity,
        credential(&second_identity),
    )?;
    relay(&second, &b2, chat, 5, &key_package.into()).await?;
    let (key_seq, wire) = received(&alice, &a, chat, message_seq, second_identity.id).await?;
    let MlsMessageBodyIn::KeyPackage(package) = wire.extract() else {
        anyhow::bail!("expected an MLS KeyPackage for the new device");
    };
    let package = package.validate(a_provider.crypto(), ProtocolVersion::Mls10)?;
    assert_eq!(
        package.leaf_node().credential().serialized_content(),
        second_identity.id
    );
    assert_eq!(
        package.leaf_node().signature_key().as_slice(),
        second_identity.public_key()
    );
    let (commit, welcome, _) = a_group.add_members(&a_provider, &a_identity, &[package])?;
    let old_epoch = a_group.epoch();
    relay(&alice, &a, chat, 6, &commit).await?;
    a_group.merge_pending_commit(&a_provider)?;
    let (commit_seq, wire) = received(&bob, &b, chat, key_seq, a_identity.id).await?;
    merge_commit(&mut b_group, &b_provider, wire)?;
    assert_ne!(b_group.epoch(), old_epoch);
    relay(&alice, &a, chat, 7, &welcome).await?;
    let (welcome_seq, wire) = received(&second, &b2, chat, commit_seq, a_identity.id).await?;
    let MlsMessageBodyIn::Welcome(welcome) = wire.extract() else {
        anyhow::bail!("expected an MLS Welcome for the new device");
    };
    let staged =
        StagedWelcome::new_from_welcome(&second_provider, config.join_config(), welcome, None)?;
    assert_eq!(
        staged.welcome_sender()?.signature_key().as_slice(),
        a_identity.public_key()
    );
    let mut second_group = staged.into_group(&second_provider)?;
    assert_eq!(a_group.epoch(), second_group.epoch());

    let excluded = a_group
        .member_leaf_index(&credential(&b_identity).credential)
        .context("missing original device")?;
    let (commit, _, _) = a_group.remove_members(&a_provider, &a_identity, &[excluded])?;
    relay(&alice, &a, chat, 8, &commit).await?;
    a_group.merge_pending_commit(&a_provider)?;
    let (removed_seq, removed) = received(&bob, &b, chat, welcome_seq, a_identity.id).await?;
    let (_, kept) = received(&second, &b2, chat, welcome_seq, a_identity.id).await?;
    merge_commit(&mut b_group, &b_provider, removed)?;
    merge_commit(&mut second_group, &second_provider, kept)?;
    assert!(!b_group.is_active());
    assert_eq!(second_group.epoch(), a_group.epoch());
    let next_text = b"message in the rotated epoch";
    let ciphertext = a_group.create_message(&a_provider, &a_identity, next_text)?;
    relay(&alice, &a, chat, 9, &ciphertext).await?;
    let (_, excluded_packet) = received(&bob, &b, chat, removed_seq, a_identity.id).await?;
    let (_, kept_packet) = received(&second, &b2, chat, removed_seq, a_identity.id).await?;
    assert!(
        b_group
            .process_message(&b_provider, excluded_packet.try_into_protocol_message()?)
            .is_err()
    );
    let decrypted =
        second_group.process_message(&second_provider, kept_packet.try_into_protocol_message()?)?;
    let ProcessedMessageContent::ApplicationMessage(application) = decrypted.into_content() else {
        anyhow::bail!("expected an MLS message after removing a device");
    };
    assert_eq!(application.into_bytes(), next_text);
    Ok(())
}

fn merge_commit(
    group: &mut MlsGroup,
    provider: &OpenMlsRustCrypto,
    message: MlsMessageIn,
) -> anyhow::Result<()> {
    let result = group.process_message(provider, message.try_into_protocol_message()?)?;
    let ProcessedMessageContent::StagedCommitMessage(commit) = result.into_content() else {
        anyhow::bail!("expected an MLS Commit");
    };
    group.merge_staged_commit(provider, *commit)?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_direct_chat_reopens_and_keeps_mls_state() -> anyhow::Result<()> {
    let (root, binary, bound, mut api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice-chat")?;
    let bob = client_at(root.path(), bound, "bob-chat")?;
    let mail = root.path().join("mail");
    let a = register(&alice, "Alice", &mail).await?;
    let b = register(&bob, "Bob", &mail).await?;
    let a_devices = alice.device_catalog("Alice", &a).await?;
    let b_devices = bob.device_catalog("Bob", &b).await?;
    bob.direct_request(&b, Action::SetPolicy(DmPolicy::AllowRequests))
        .await?;
    let request = Action::Request {
        username: "Bob".into(),
        client_op_id: [1; 16],
    };
    let Reply::Updated(pending) = alice.direct_request(&a, request.clone()).await? else {
        anyhow::bail!("missing chat request");
    };
    let Reply::Updated(b_request) = bob
        .direct_request(
            &b,
            Action::Resolve {
                id: pending.id,
                decision: Decision::Accept,
            },
        )
        .await?
    else {
        anyhow::bail!("chat request could not be accepted");
    };
    let Reply::Updated(a_request) = alice.direct_request(&a, request).await? else {
        anyhow::bail!("missing accepted chat request");
    };
    assert!(
        alice
            .sync_direct_chat("Alice", &a, &a_request, None)
            .await
            .is_err()
    );
    alice
        .peer_devices(
            "Alice",
            &a,
            &a_request,
            Some(&b_devices.entries[0].fingerprint),
        )
        .await?;
    bob.peer_devices(
        "Bob",
        &b,
        &b_request,
        Some(&a_devices.entries[0].fingerprint),
    )
    .await?;
    assert!(
        !alice
            .sync_direct_chat("Alice", &a, &a_request, None)
            .await?
            .ready
    );
    assert!(
        !bob.sync_direct_chat("Bob", &b, &b_request, None)
            .await?
            .ready
    );
    assert!(
        alice
            .sync_direct_chat("Alice", &a, &a_request, None)
            .await?
            .ready
    );
    assert!(
        bob.sync_direct_chat("Bob", &b, &b_request, None)
            .await?
            .ready
    );

    let secret = "**First encrypted Vox message** with `inline code`";
    let sent = alice
        .sync_direct_chat("Alice", &a, &a_request, Some(secret.into()))
        .await?;
    assert!(!sent.queued && sent.messages.len() == 1 && sent.messages[0].mine);
    let Reply::RelayPackets(packets) = bob
        .direct_request(
            &b,
            Action::RelayHistory {
                id: pending.id,
                after: 2,
            },
        )
        .await?
    else {
        anyhow::bail!("missing encrypted payload");
    };
    assert_eq!(packets.len(), 1);
    assert!(
        !packets[0]
            .packet
            .windows(secret.len())
            .any(|window| window == secret.as_bytes())
    );

    api.stop()?;
    let mut api = Api::start(&binary, root.path(), bound).await?;
    let bob = client_at(root.path(), bound, "bob-chat")?;
    let received = bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    assert_eq!(received.messages.len(), 1);
    assert!(!received.messages[0].mine);
    assert_eq!(received.messages[0].text, secret);
    let (cached, cached_messages) = tokio::sync::oneshot::channel();
    let answer = "reply from the reopened Windows profile";
    tokio::try_join!(
        bob.sync_direct_chat_with_cache("Bob", &b, &b_request, None, Some(cached)),
        bob.sync_direct_chat("Bob", &b, &b_request, Some(answer.into())),
    )?;
    let cached = cached_messages.await?;
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].text, secret);
    let alice = client_at(root.path(), bound, "alice-chat")?;
    let reopened = alice
        .sync_direct_chat("Alice", &a, &a_request, None)
        .await?;
    assert_eq!(reopened.messages.len(), 2);
    assert_eq!(reopened.messages[1].text, answer);

    let scope = AttachmentScope::Direct(a_request.id);
    let picture = hex::decode(concat!(
        "89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c02",
        "0000000b4944415478da6364f80f00010501012718e3660000000049454e44ae426082",
    ))?;
    let source = root.path().join("sample.png");
    fs::write(&source, &picture)?;
    let sent_file = alice.upload_attachment(&a, scope, 0, &source).await?;
    let published = alice
        .sync_direct_chat("Alice", &a, &a_request, Some(sent_file.message()?))
        .await?;
    assert!(!published.queued);
    let received = bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    let received_file = Attachment::from_message(
        &received
            .messages
            .last()
            .context("missing photo message")?
            .text,
    )
    .context("missing photo descriptor")?;
    assert_eq!(received_file.name, "sample.png");
    let saved = root.path().join("received.png");
    bob.download_attachment(&b, scope, &received_file, &saved)
        .await?;
    assert_eq!(fs::read(saved)?, picture);
    let preview = bob
        .attachment_thumbnail("Bob", &b, scope, &received_file)
        .await?;
    assert_eq!(preview.dimensions(), (1, 1));
    let warm = bob
        .attachment_thumbnail("Bob", &b, scope, &received_file)
        .await?;
    assert_eq!(warm, preview);

    use crate::auth_net::archive::{Entry, RecoveryKey};
    use sha2::{Digest, Sha256};
    let staging = tempfile::tempdir()?;
    let key = RecoveryKey::generate()?;
    bob.export_dm_archive("Bob", &b, &b_request, staging.path(), &key)
        .await?;
    let imported_key = RecoveryKey::parse(&key.encoded())?;
    let portable = tempfile::tempdir()?;
    fs::copy(
        staging.path().join("vox-dm.v1"),
        portable.path().join("vox-dm.v1"),
    )?;
    let late = alice
        .sync_direct_chat(
            "Alice",
            &a,
            &a_request,
            Some("after archive boundary".into()),
        )
        .await?;
    assert_eq!(late.messages.len(), 4);
    assert_eq!(
        bob.pending_dm_notifications("Bob", &b).await?,
        vec![b_request.id]
    );
    assert!(bob.pending_dm_notifications("Bob", &b).await?.is_empty());
    let (_, activated) = bob.open_notified_dm("Bob", &b, b_request.id).await?;
    assert_eq!(
        activated.messages.last().context("missing message")?.text,
        "after archive boundary"
    );

    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    let bob_other = client_at(root.path(), bound, "bob-chat-other")?;
    let other_session = sign_in(&bob_other, "Bob").await?;
    let catalog = bob_other.device_catalog("Bob", &other_session).await?;
    bob_other
        .revoke_device("Bob", &other_session, b_devices.entries[0].id)
        .await?;
    let denied_path = root.path().join("revoked.png");
    assert!(
        bob.download_attachment(&b, scope, &received_file, &denied_path)
            .await
            .is_err()
    );
    assert!(!denied_path.exists());
    assert!(
        bob.attachment_thumbnail("Bob", &b, scope, &received_file)
            .await
            .is_err()
    );
    let (cached, cached_messages) = tokio::sync::oneshot::channel();
    assert!(
        bob.sync_direct_chat_with_cache("Bob", &b, &b_request, None, Some(cached))
            .await
            .is_err()
    );
    assert!(cached_messages.await.is_err());
    assert!(bob.open_notified_dm("Bob", &b, b_request.id).await.is_err());
    let snapshot = bob_other.import_dm_archive("Bob", portable.path(), &imported_key)?;
    assert_eq!(snapshot.entries.len(), 3);
    assert!(matches!(&snapshot.entries[0], Entry::Text { text, mine: false } if text == secret));
    let restored = root.path().join("restored.png");
    snapshot.write_attachment(2, &restored)?;
    assert_eq!(
        Sha256::digest(fs::read(restored)?),
        Sha256::digest(&picture)
    );
    let current = catalog
        .entries
        .iter()
        .find(|entry| entry.state == TrustState::Local)
        .context("missing new local device")?;
    let unverified = alice.peer_devices("Alice", &a, &a_request, None).await?;
    assert!(
        unverified
            .entries
            .iter()
            .any(|entry| { entry.id == current.id && entry.state == TrustState::Unverified })
    );
    alice
        .peer_devices("Alice", &a, &a_request, Some(&current.fingerprint))
        .await?;
    assert!(
        alice
            .sync_direct_chat(
                "Alice",
                &a,
                &a_request,
                Some("must wait for rekeying".into())
            )
            .await
            .is_err()
    );
    Ok(())
}
