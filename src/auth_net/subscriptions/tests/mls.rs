use super::*;
use crate::auth_net::devices::Identity;
use anyhow::ensure;
use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::*;
use openmls_rust_crypto::OpenMlsRustCrypto;
use vox_protocol::direct::{Decision, DirectAction as Action, DirectResult as Reply, DmPolicy};

const SUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519;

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

    let secret = "first encrypted Vox message";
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
    let _api = Api::start(&binary, root.path(), bound).await?;
    let bob = client_at(root.path(), bound, "bob-chat")?;
    let received = bob.sync_direct_chat("Bob", &b, &b_request, None).await?;
    assert_eq!(received.messages.len(), 1);
    assert!(!received.messages[0].mine);
    assert_eq!(received.messages[0].text, secret);
    let answer = "reply from the reopened Windows profile";
    bob.sync_direct_chat("Bob", &b, &b_request, Some(answer.into()))
        .await?;
    let alice = client_at(root.path(), bound, "alice-chat")?;
    let reopened = alice
        .sync_direct_chat("Alice", &a, &a_request, None)
        .await?;
    assert_eq!(reopened.messages.len(), 2);
    assert_eq!(reopened.messages[1].text, answer);

    let bob_other = client_at(root.path(), bound, "bob-chat-other")?;
    let other_session = sign_in(&bob_other, "Bob").await?;
    let catalog = bob_other.device_catalog("Bob", &other_session).await?;
    bob_other
        .revoke_device("Bob", &other_session, b_devices.entries[0].id)
        .await?;
    let current = catalog
        .entries
        .iter()
        .find(|entry| entry.state == TrustState::Local)
        .context("missing new local device")?;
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
