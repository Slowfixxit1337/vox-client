use super::*;
use crate::auth_net::TrustState;
use std::{
    fs,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command},
};
use vox_protocol::{
    EventCursor,
    auth::{Operation, Outcome},
    presence::PublicPresence,
    social::{
        Contact, PrivacyAction, PrivacyResult, Relationship, Resolution, SocialAction, SocialError,
        SocialResult,
    },
};

mod mls;

#[cfg(feature = "webrtc")]
#[tokio::test]
#[ignore = "requires Windows audio endpoints, VOX_TEST_EVENTS_API, VOX_TEST_EVENTS_TLS and a local SFU binary"]
async fn wss_product_voice_three_devices_rotate_after_revocation() -> Result<()> {
    use crate::auth_net::{VoiceStatus, VoiceTarget};
    use vox_protocol::calls::{CallAction, CallPhase, CallResult};
    use vox_protocol::community::{ChannelKind, CommunityAction, CommunityResult};
    use vox_protocol::direct::{Decision, DirectAction, DirectResult, DmPolicy};

    let (root, binary, bound, mut api) = fixture().await?;
    api.stop()?;
    let sfu_binary = binary.with_file_name("vox-sfu.exe");
    ensure!(sfu_binary.is_file(), "Build vox-sfu beside vox-api");
    let control = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let port = std::net::UdpSocket::bind("0.0.0.0:0")?.local_addr()?.port();
    let host = std::env::var("VOX_TEST_VOICE_UDP_IP").unwrap_or_else(|_| "127.0.0.1".into());
    let advertised = SocketAddr::new(host.parse()?, port);
    fs::write(root.path().join("sfu.key"), "31".repeat(32))?;
    fs::write(
        root.path().join("sfu.toml"),
        format!(
            "control_bind = \"{control}\"\nudp_bind = \"0.0.0.0:{port}\"\nadvertised_udp = \"{advertised}\"\ncontrol_key_file = \"sfu.key\"\n"
        ),
    )?;
    let api_config = root.path().join("api.toml");
    let config = fs::read_to_string(&api_config)?;
    fs::write(
        &api_config,
        format!(
            "voice_url = \"wss://{bound}/v1/voice\"\nsfu_control = \"{control}\"\nsfu_control_key_file = \"sfu.key\"\n{config}"
        ),
    )?;
    let _worker = Api(Command::new(sfu_binary)
        .current_dir(root.path())
        .args(["--config", "sfu.toml"])
        .spawn()?);
    let _api = Api::start(&binary, root.path(), bound).await?;
    let owner = client_at(root.path(), bound, "voice-owner")?;
    let username = "Owner";
    let session = register(&owner, username, &root.path().join("mail")).await?;
    let devices = owner.device_catalog(username, &session).await?;
    let device = devices.entries.first().context("missing local device")?.id;
    let CommunityResult::Opened(community) = owner
        .community(
            &session,
            CommunityAction::Create {
                name: "Product voice probe".into(),
                rules: String::new(),
                client_op_id: [4; 16],
            },
        )
        .await?
    else {
        anyhow::bail!("missing voice community")
    };
    let channel = community
        .channels
        .iter()
        .find(|channel| channel.kind == ChannelKind::Voice)
        .context("missing voice channel")?
        .id;
    let CommunityResult::Invite(invite) = owner
        .community(
            &session,
            CommunityAction::CreateInvite {
                community: community.membership.id,
                max_uses: Some(2),
                lifetime_seconds: 600,
            },
        )
        .await?
    else {
        anyhow::bail!("missing voice invite")
    };
    let mut peers = vec![(
        owner,
        username,
        session,
        devices.entries[0].fingerprint.clone(),
    )];
    for name in ["Alice", "Bob"] {
        let client = client_at(root.path(), bound, name)?;
        let token = register(&client, name, &root.path().join("mail")).await?;
        assert!(matches!(
            client
                .community(&token, CommunityAction::Join { code: invite.code })
                .await?,
            CommunityResult::Opened(_)
        ));
        let snapshot = client.device_catalog(name, &token).await?;
        peers.push((client, name, token, snapshot.entries[0].fingerprint.clone()));
    }
    for (client, _, token, _) in &peers {
        assert!(matches!(
            client
                .direct_request(token, DirectAction::SetPolicy(DmPolicy::AllowRequests))
                .await?,
            DirectResult::PolicySet
        ));
    }
    for (index, (a, a_name, a_token, a_key)) in peers.iter().enumerate() {
        for (offset, (b, b_name, b_token, b_key)) in peers.iter().enumerate().skip(index + 1) {
            let request = DirectAction::Request {
                username: (*b_name).into(),
                client_op_id: [offset as u8; 16],
            };
            let DirectResult::Updated(pending) = a.direct_request(a_token, request.clone()).await?
            else {
                anyhow::bail!("missing voice trust request")
            };
            let DirectResult::Updated(b_request) = b
                .direct_request(
                    b_token,
                    DirectAction::Resolve {
                        id: pending.id,
                        decision: Decision::Accept,
                    },
                )
                .await?
            else {
                anyhow::bail!("voice trust request refused")
            };
            let DirectResult::Updated(a_request) = a.direct_request(a_token, request).await? else {
                anyhow::bail!("missing accepted voice trust request")
            };
            a.peer_devices(a_name, a_token, &a_request, Some(b_key))
                .await?;
            b.peer_devices(b_name, b_token, &b_request, Some(a_key))
                .await?;
        }
    }
    let admin = client_at(root.path(), bound, "voice-owner-admin")?;
    let Outcome::Authenticated {
        session: admin_token,
        ..
    } = admin
        .call(Operation::SignIn {
            login: username.into(),
            password: TEST_PASSWORD.into(),
        })
        .await?
    else {
        anyhow::bail!("missing administrator session")
    };
    let (a, a_name, a_token, _) = peers[1].clone();
    let (b, b_name, b_token, _) = peers[2].clone();
    let mut tasks = tokio::task::JoinSet::new();
    let mut updates = Vec::new();
    for (client, name, token, _) in peers {
        let (status, update) = watch::channel(VoiceStatus::Connecting);
        updates.push(update);
        tasks.spawn(async move {
            let (_mute, muted) = watch::channel(true);
            let (_select, selection) = watch::channel(crate::voice::AudioSelection::default());
            let (audio, _devices) = watch::channel(crate::voice::AudioDevices::default());
            (
                name,
                client
                    .run_voice(
                        name,
                        &token,
                        VoiceTarget::Channel(channel),
                        status,
                        muted,
                        selection,
                        audio,
                    )
                    .await,
            )
        });
    }
    let connected = |updates: &[watch::Receiver<VoiceStatus>]| {
        let status = *updates[0].borrow();
        if let VoiceStatus::Connected { generation, epoch } = status
            && epoch > 0
            && updates.iter().all(|update| *update.borrow() == status)
        {
            Some(generation)
        } else {
            None
        }
    };
    let generation = timeout(Duration::from_secs(18), async {
        loop {
            if let Some(generation) = connected(&updates) { break Ok(generation); }
            tokio::select! {
                reply = tasks.join_next() => anyhow::bail!("voice ended before all peers connected: {reply:?}"),
                _ = sleep(Duration::from_millis(50)) => {}
            }
        }
    }).await.context("Timed out connecting three Windows product voice peers through SFU")??;
    let reply = admin
        .call(Operation::RevokeDevice {
            session: admin_token,
            device_id: device,
        })
        .await?;
    assert!(matches!(reply, Outcome::DeviceRevoked));
    let (revoked, result) = timeout(Duration::from_secs(12), tasks.join_next())
        .await?
        .context("missing revoked voice task")??;
    assert_eq!(revoked, username);
    assert!(result.is_err());
    timeout(Duration::from_secs(18), async {
        loop {
            if connected(&updates[1..]).is_some_and(|next| next != generation) {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::select! {
                reply = tasks.join_next() => anyhow::bail!("retained voice task ended: {reply:?}"),
                _ = sleep(Duration::from_millis(50)) => {}
            }
        }
    })
    .await
    .context("Remaining Windows peers did not reconnect with a fresh MLS group")??;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let call_id = [88; 16];
    let ring = CallAction::Ring {
        peer: b_name.into(),
        operation: call_id,
    };
    assert!(matches!(
        a.call(Operation::Call {
            session: a_token.clone(),
            action: ring.clone()
        })
        .await?,
        Outcome::Rejected {
            code: vox_protocol::auth::AuthError::Unavailable,
            ..
        }
    ));
    let SocialResult::Updated(friend) = a
        .social(
            &a_token,
            SocialAction::Send {
                username: b_name.into(),
                client_op_id: [77; 16],
            },
        )
        .await?
    else {
        anyhow::bail!("missing friend request")
    };
    assert!(matches!(
        b.social(
            &b_token,
            SocialAction::Resolve {
                request_id: friend.request_id,
                action: Resolution::Accept,
            }
        )
        .await?,
        SocialResult::Updated(Contact {
            relationship: Relationship::Friend,
            ..
        })
    ));
    assert!(matches!(
        a.call(Operation::Call {
            session: a_token.clone(),
            action: ring
        })
        .await?,
        Outcome::Call(CallResult::Updated)
    ));
    let Outcome::Call(CallResult::Calls(calls)) = b
        .call(Operation::Call {
            session: b_token.clone(),
            action: CallAction::List,
        })
        .await?
    else {
        anyhow::bail!("missing incoming call")
    };
    assert!(
        matches!(calls.as_slice(), [call] if call.incoming && call.id == call_id && call.phase == CallPhase::Ringing)
    );
    let (status, _notice) = watch::channel(VoiceStatus::Connecting);
    let (_mute, muted) = watch::channel(true);
    let (_select, selection) = watch::channel(crate::voice::AudioSelection::default());
    let (audio, _devices) = watch::channel(crate::voice::AudioDevices::default());
    assert!(
        a.run_voice(
            a_name,
            &a_token,
            VoiceTarget::Call(call_id),
            status,
            muted,
            selection,
            audio
        )
        .await
        .is_err()
    );
    assert!(matches!(
        b.call(Operation::Call {
            session: b_token.clone(),
            action: CallAction::Answer {
                id: call_id,
                accept: true
            },
        })
        .await?,
        Outcome::Call(CallResult::Updated)
    ));
    updates.clear();
    for (client, name, token) in [(a.clone(), a_name, a_token.clone()), (b, b_name, b_token)] {
        let (status, update) = watch::channel(VoiceStatus::Connecting);
        updates.push(update);
        tasks.spawn(async move {
            let (_mute, muted) = watch::channel(true);
            let (_select, selection) = watch::channel(crate::voice::AudioSelection::default());
            let (audio, _devices) = watch::channel(crate::voice::AudioDevices::default());
            (
                name,
                client
                    .run_voice(
                        name,
                        &token,
                        VoiceTarget::Call(call_id),
                        status,
                        muted,
                        selection,
                        audio,
                    )
                    .await,
            )
        });
    }
    timeout(Duration::from_secs(18), async {
        loop {
            if connected(&updates).is_some() { return Ok::<_, anyhow::Error>(()); }
            tokio::select! {
                reply = tasks.join_next() => anyhow::bail!("personal call ended before connecting: {reply:?}"),
                _ = sleep(Duration::from_millis(50)) => {}
            }
        }
    }).await.context("Personal call did not establish encrypted media")??;
    assert!(matches!(
        a.call(Operation::Call {
            session: a_token,
            action: CallAction::End { id: call_id }
        })
        .await?,
        Outcome::Call(CallResult::Updated)
    ));
    for _ in 0..2 {
        let (_, ended) = timeout(Duration::from_secs(12), tasks.join_next())
            .await?
            .context("missing call task")??;
        assert!(
            ended.is_err(),
            "Ended call must no longer admit this device"
        );
    }
    Ok(())
}

#[test]
fn checkpoint_discards_duplicate_events_and_rejects_gaps() -> Result<()> {
    let stream = [42; 16];
    let initial = AccountSnapshot {
        cursor: EventCursor {
            stream,
            sequence: 4,
        },
        devices: vec![],
    };
    let record = DeviceRecord {
        device_id: [7; 16],
        public_key: [8; 32],
        revoked: false,
    };
    let event = |sequence, devices| vox_protocol::AccountEvent {
        sequence,
        change: AccountChange::DeviceDirectoryChanged { devices },
    };
    let checkpoint = Checkpoint(Some(initial.clone()));
    assert!(
        checkpoint
            .apply(AccountEvents {
                stream,
                events: vec![event(6, vec![record.clone()])],
            })
            .is_err()
    );
    assert_eq!(checkpoint.0, Some(initial));
    let batch = AccountEvents {
        stream,
        events: vec![event(4, vec![]), event(5, vec![record.clone()])],
    };
    let next = checkpoint.apply(batch.clone())?.context("missing update")?;
    assert_eq!(next.cursor.sequence, 5);
    assert_eq!(next.devices, vec![record]);
    assert!(Checkpoint(Some(next)).apply(batch)?.is_none());
    Ok(())
}

struct Api(Child);

impl Api {
    async fn start(binary: &Path, root: &Path, bound: SocketAddr) -> Result<Self> {
        let mut api = Self(
            Command::new(binary)
                .current_dir(root)
                .args(["--config", "api.toml"])
                .spawn()?,
        );
        timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = api.0.try_wait()? {
                    anyhow::bail!("vox-api exited during startup: {status}");
                }
                if tokio::net::TcpStream::connect(bound).await.is_ok() {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        Ok(api)
    }

    fn stop(&mut self) -> Result<()> {
        self.0.kill()?;
        self.0.wait()?;
        Ok(())
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.stop();
        }
    }
}

async fn fixture() -> Result<(tempfile::TempDir, PathBuf, SocketAddr, Api)> {
    let binary = PathBuf::from(std::env::var("VOX_TEST_EVENTS_API")?).canonicalize()?;
    let tls = PathBuf::from(std::env::var("VOX_TEST_EVENTS_TLS")?);
    let root = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let bound = listener.local_addr()?;
    drop(listener);
    for file in ["ca.pem", "server.pem", "server.key"] {
        fs::copy(tls.join(file), root.path().join(file))?;
    }
    fs::write(root.path().join("auth.key"), "81".repeat(32))?;
    fs::write(
        root.path().join("api.toml"),
        format!(
            "bind = \"{bound}\"\ntls_cert = \"server.pem\"\ntls_key = \"server.key\"\n\
         [auth]\ndatabase = \"accounts.sqlite\"\ncode_key_file = \"auth.key\"\ntest_outbox = \"mail\"\n"
        ),
    )?;
    let api = Api::start(&binary, root.path(), bound).await?;
    Ok((root, binary, bound, api))
}

fn client_at(root: &Path, bound: SocketAddr, profile: &str) -> Result<Client> {
    Client::from_options(&[
        "--server".into(),
        bound.to_string(),
        "--ca".into(),
        root.join("ca.pem").display().to_string(),
        "--profile-dir".into(),
        root.join(profile).display().to_string(),
    ])
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_resume_across_disconnect_and_api_restart() -> Result<()> {
    let (root, binary, bound, mut api) = fixture().await?;
    let client = client_at(root.path(), bound, "first")?;
    let second = client_at(root.path(), bound, "second")?;
    let username = "resume_check";
    let session = register(&client, username, &root.path().join("mail")).await?;
    let store = client.device_store(username)?;
    let mut checkpoint = Checkpoint::load(&store)?;
    assert!(checkpoint.0.is_none());
    let (mut socket, _) = client.open_subscription().await?;
    let mut id = 2;
    assert!(
        checkpoint
            .sync(&mut socket, &store, &session, &mut id)
            .await?
    );
    let initial = checkpoint.0.clone().context("missing initial snapshot")?;
    assert_eq!(initial.cursor.sequence, 0);

    // Disconnect before writing events, and retry one mutation on the server.
    drop(socket);
    client.register_device(username, &session).await?;
    client.register_device(username, &session).await?;
    let Outcome::Authenticated {
        session: second_session,
        ..
    } = second
        .call(Operation::SignIn {
            login: username.into(),
            password: TEST_PASSWORD.into(),
        })
        .await?
    else {
        anyhow::bail!("second device could not sign in");
    };
    second.register_device(username, &second_session).await?;
    api.stop()?;
    let mut api = Api::start(&binary, root.path(), bound).await?;

    // Read the exact missed sequence from a new socket and process, then replay it.
    let (mut socket, _) = client.open_subscription().await?;
    let request = Resume {
        session: session.clone(),
        cursor: Some(initial.cursor),
    };
    let batch: AccountEvents = response(&request_reply(&mut socket, 2, &request).await?, 2)?;
    assert_eq!(
        batch
            .events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(batch.stream, initial.cursor.stream);
    let mut id = 3;
    assert!(
        checkpoint
            .sync(&mut socket, &store, &session, &mut id)
            .await?
    );
    let replayed = Checkpoint::load(&store)?;
    assert_eq!(replayed.0, checkpoint.0);
    assert!(replayed.apply(batch)?.is_none());
    let mut stale = initial;
    stale.cursor.sequence = 20;
    let mut stale = Checkpoint(Some(stale));
    assert!(stale.sync(&mut socket, &store, &session, &mut id).await?);
    assert_eq!(stale.0, replayed.0);
    drop(socket);

    // Keep the production worker running across another process restart.
    let (updates, mut receiver) = watch::channel(None);
    let (presence, mut statuses) = watch::channel(None);
    let worker_client = client.clone();
    let worker_session = session.clone();
    let worker = tokio::spawn(async move {
        worker_client
            .subscribe_devices(username, worker_session, updates, presence)
            .await;
    });
    let current = wait_for_update(&mut receiver).await?;
    assert_eq!(Some(&current), replayed.0.as_ref());
    assert!(statuses.borrow_and_update().is_some());
    let id = second
        .device_catalog(username, &second_session)
        .await?
        .entries[0]
        .id;
    api.stop()?;
    timeout(Duration::from_secs(5), statuses.changed()).await??;
    assert!(statuses.borrow_and_update().is_none());
    let _api = Api::start(&binary, root.path(), bound).await?;
    client.revoke_device(username, &session, id).await?;
    let next = wait_for_update(&mut receiver).await?;
    assert!(statuses.borrow_and_update().is_some());
    assert_eq!(next.cursor.sequence, 3);
    assert_eq!(next.cursor.stream, current.cursor.stream);
    let directory = client.project_devices(username, next.devices.clone())?;
    assert!(
        directory
            .entries
            .iter()
            .any(|entry| entry.id == id && entry.state == TrustState::Revoked)
    );
    assert_eq!(Checkpoint::load(&store)?.0, Some(next));
    // An idle heartbeat must not publish the same revision again.
    assert!(
        timeout(Duration::from_secs(10), receiver.changed())
            .await
            .is_err()
    );
    drop(receiver);
    timeout(Duration::from_secs(2), worker).await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_friends_requests_race_replay_and_offline_cache() -> Result<()> {
    let (root, binary, bound, mut api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice-profile")?;
    let bob = client_at(root.path(), bound, "bob-profile")?;
    let outbox = root.path().join("mail");
    let alice_token = register(&alice, "Alice", &outbox).await?;
    let bob_token = register(&bob, "Bob", &outbox).await?;
    let mut legacy = crate::open(
        format!("wss://{bound}/v1/subscriptions"),
        bob.tls.clone(),
        CAP_FRAME_E2EE | CAP_ACCOUNT_EVENTS,
    )
    .await?;
    let old_snapshot: AccountSnapshot = response(
        &request_reply(
            &mut legacy,
            2,
            &GetAccountSnapshot {
                session: bob_token.clone(),
            },
        )
        .await?,
        2,
    )?;
    let (mut current, _) = bob.open_subscription().await?;
    assert!(
        alice
            .social_directory("Alice", &alice_token)
            .await?
            .is_empty()
    );
    assert_eq!(
        alice.social(&alice_token, send("@aLiCe", 0)).await?,
        SocialResult::Rejected(SocialError::OwnUsername)
    );
    assert_eq!(
        alice.social(&alice_token, send("!bad", 0)).await?,
        SocialResult::Rejected(SocialError::InvalidUsername)
    );
    assert_eq!(
        alice.social(&alice_token, send("missing", 0)).await?,
        SocialResult::Rejected(SocialError::Unavailable)
    );
    let request = updated(alice.social(&alice_token, send("@bOB", 1)).await?)?;
    assert_eq!(request.relationship, Relationship::Outgoing);
    for operation in [1, 2] {
        assert_eq!(
            alice.social(&alice_token, send("Bob", operation)).await?,
            SocialResult::Updated(request.clone())
        );
    }
    let incoming = updated(bob.social(&bob_token, send("Alice", 5)).await?)?;
    assert_eq!(incoming.relationship, Relationship::Incoming);
    assert_eq!(incoming.request_id, request.request_id);
    assert_eq!(
        bob.social_directory("Bob", &bob_token).await?,
        vec![incoming]
    );

    let resume = Resume {
        session: bob_token.clone(),
        cursor: Some(old_snapshot.cursor),
    };
    response::<SnapshotRequired>(&request_reply(&mut legacy, 3, &resume).await?, 3)?;
    let batch: AccountEvents = response(&request_reply(&mut current, 2, &resume).await?, 2)?;
    assert_eq!(
        batch.events,
        vec![vox_protocol::AccountEvent {
            sequence: old_snapshot.cursor.sequence + 1,
            change: AccountChange::SocialChanged,
        }]
    );

    let id = request.request_id;
    let (accept, cancel) = tokio::join!(
        bob.social(&bob_token, resolve(id, Resolution::Accept)),
        alice.social(&alice_token, resolve(id, Resolution::Cancel)),
    );
    let accepted = updated(accept?)?.relationship;
    assert_eq!(accepted, updated(cancel?)?.relationship);
    let friend_id = if accepted == Relationship::Canceled {
        let next = updated(alice.social(&alice_token, send("Bob", 3)).await?)?;
        assert_ne!(next.request_id, id);
        assert_eq!(
            updated(
                bob.social(&bob_token, resolve(next.request_id, Resolution::Accept))
                    .await?
            )?
            .relationship,
            Relationship::Friend
        );
        next.request_id
    } else {
        assert_eq!(accepted, Relationship::Friend);
        id
    };
    let friends = alice.social_directory("Alice", &alice_token).await?;
    assert_eq!(friends.len(), 1);
    assert_eq!(friends[0].relationship, Relationship::Friend);
    assert_eq!(
        bob.social_directory("Bob", &bob_token).await?[0].relationship,
        Relationship::Friend
    );
    drop(current);
    drop(legacy);
    api.stop()?;
    assert_eq!(
        alice.saved_social_directory("Alice")?,
        Some(friends.clone())
    );
    let _api = Api::start(&binary, root.path(), bound).await?;
    assert_eq!(
        alice.social_directory("Alice", &alice_token).await?,
        friends
    );
    assert_eq!(
        updated(
            bob.social(&bob_token, resolve(friend_id, Resolution::Remove))
                .await?
        )?
        .relationship,
        Relationship::Removed
    );
    let next = updated(alice.social(&alice_token, send("Bob", 4)).await?)?;
    assert_eq!(
        updated(
            bob.social(&bob_token, resolve(next.request_id, Resolution::Decline))
                .await?
        )?
        .relationship,
        Relationship::Declined
    );
    let replay = updated(alice.social(&alice_token, send("Bob", 4)).await?)?;
    assert_eq!(replay.request_id, next.request_id);
    assert_eq!(replay.relationship, Relationship::Declined);
    assert!(bob.social_directory("Bob", &bob_token).await?.is_empty());
    Ok(())
}

fn send(username: &str, operation: u8) -> SocialAction {
    SocialAction::Send {
        username: username.into(),
        client_op_id: [operation; 16],
    }
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_presence_is_private_and_tracks_each_connection() -> Result<()> {
    let (root, binary, bound, mut api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice-profile")?;
    let bob = client_at(root.path(), bound, "bob-profile")?;
    let outbox = root.path().join("mail");
    let alice_token = register(&alice, "Alice", &outbox).await?;
    let bob_token = register(&bob, "Bob", &outbox).await?;
    let bob_other = sign_in(&bob, "Bob").await?;
    let mut alice_ws = alice.open_subscription().await?;
    let mut bob_ws = bob.open_subscription().await?;
    assert!(alice_ws.1 & CAP_PRESENCE != 0 && bob_ws.1 & CAP_PRESENCE != 0);
    let mut alice_id = 2;
    let mut bob_id = 2;
    assert!(
        presence_sample(&mut alice_ws.0, &mut alice_id, &alice_token)
            .await?
            .friends
            .is_empty()
    );
    presence_sample(&mut bob_ws.0, &mut bob_id, &bob_token).await?;
    let request = updated(alice.social(&alice_token, send("Bob", 1)).await?)?;
    assert!(
        presence_sample(&mut bob_ws.0, &mut bob_id, &bob_token)
            .await?
            .friends
            .is_empty()
    );
    bob.social(&bob_token, resolve(request.request_id, Resolution::Accept))
        .await?;
    assert_eq!(
        bob_status(&mut alice_ws.0, &mut alice_id, &alice_token).await?,
        PublicPresence::Online
    );

    for (mode, public) in [
        (PresenceMode::Away, PublicPresence::Away),
        (PresenceMode::DoNotDisturb, PublicPresence::DoNotDisturb),
        (PresenceMode::Invisible, PublicPresence::Offline),
        (PresenceMode::Online, PublicPresence::Online),
    ] {
        bob.set_presence_mode(&bob_other, mode).await?;
        assert_eq!(
            presence_sample(&mut bob_ws.0, &mut bob_id, &bob_token)
                .await?
                .mode,
            mode
        );
        assert_eq!(
            bob_status(&mut alice_ws.0, &mut alice_id, &alice_token).await?,
            public
        );
    }

    let mut second = bob.open_subscription().await?.0;
    let mut second_id = 2;
    presence_sample(&mut second, &mut second_id, &bob_other).await?;
    drop(bob_ws);
    bob.call(Operation::SignOut { session: bob_token }).await?;
    assert_eq!(
        bob_status(&mut alice_ws.0, &mut alice_id, &alice_token).await?,
        PublicPresence::Online
    );
    bob.call(Operation::SignOut {
        session: bob_other.clone(),
    })
    .await?;
    assert_eq!(
        bob_status(&mut alice_ws.0, &mut alice_id, &alice_token).await?,
        PublicPresence::Offline
    );
    assert!(
        poll_presence(&mut second, second_id, &bob_other)
            .await?
            .is_none()
    );
    drop(second);

    let bob_token = sign_in(&bob, "Bob").await?;
    bob.set_presence_mode(&bob_token, PresenceMode::Invisible)
        .await?;
    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    let mut alice_ws = alice.open_subscription().await?.0;
    let mut alice_id = 2;
    assert_eq!(
        bob_status(&mut alice_ws, &mut alice_id, &alice_token).await?,
        PublicPresence::Offline
    );

    let (updates, receiver) = watch::channel(None);
    let (presence, mut statuses) = watch::channel(None);
    let worker_bob = bob.clone();
    let worker_token = bob_token.clone();
    let worker = tokio::spawn(async move {
        worker_bob
            .subscribe_devices("Bob", worker_token, updates, presence)
            .await;
    });
    timeout(REPLY_TIMEOUT, statuses.changed()).await??;
    assert_eq!(
        statuses
            .borrow_and_update()
            .as_ref()
            .context("missing live presence")?
            .mode,
        PresenceMode::Invisible
    );
    assert_eq!(
        bob_status(&mut alice_ws, &mut alice_id, &alice_token).await?,
        PublicPresence::Offline
    );
    bob.set_presence_mode(&bob_token, PresenceMode::Online)
        .await?;
    assert_eq!(
        bob_status(&mut alice_ws, &mut alice_id, &alice_token).await?,
        PublicPresence::Online
    );
    drop(receiver);
    timeout(Duration::from_secs(2), worker).await??;
    // The server can be waiting on an in-flight Resume heartbeat when the socket closes.
    timeout(Duration::from_secs(12), async {
        while bob_status(&mut alice_ws, &mut alice_id, &alice_token).await?
            != PublicPresence::Offline
        {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let mut reconnected = bob.open_subscription().await?.0;
    assert!(
        poll_presence(&mut reconnected, 2, &bob_token)
            .await?
            .is_some()
    );
    assert_eq!(
        alice
            .contact_privacy(
                &alice_token,
                PrivacyAction::Block {
                    username: "@Bob".into()
                }
            )
            .await?,
        PrivacyResult::Updated
    );
    assert!(
        presence_sample(&mut alice_ws, &mut alice_id, &alice_token)
            .await?
            .friends
            .is_empty()
    );
    assert_eq!(
        alice
            .contact_privacy(&alice_token, PrivacyAction::ListBlocks)
            .await?,
        PrivacyResult::BlockedContacts(vec!["Bob".into()])
    );
    assert_eq!(
        bob.contact_privacy(&bob_token, PrivacyAction::ListBlocks)
            .await?,
        PrivacyResult::BlockedContacts(vec![])
    );
    for (client, session, peer) in [(&alice, &alice_token, "Bob"), (&bob, &bob_token, "Alice")] {
        assert_eq!(
            client.social(session, send(peer, 45)).await?,
            SocialResult::Rejected(SocialError::Unavailable)
        );
    }
    assert_eq!(
        bob.social(&bob_token, resolve(request.request_id, Resolution::Accept))
            .await?,
        SocialResult::Rejected(SocialError::Unavailable)
    );
    assert_eq!(
        alice
            .contact_privacy(
                &alice_token,
                PrivacyAction::Unblock {
                    username: "Bob".into()
                }
            )
            .await?,
        PrivacyResult::Updated
    );
    assert!(
        alice
            .social_directory("Alice", &alice_token)
            .await?
            .is_empty()
    );
    assert_eq!(
        updated(alice.social(&alice_token, send("Bob", 46)).await?)?.relationship,
        Relationship::Outgoing
    );
    Ok(())
}

async fn sign_in(client: &Client, username: &str) -> Result<String> {
    match client
        .call(Operation::SignIn {
            login: username.into(),
            password: TEST_PASSWORD.into(),
        })
        .await?
    {
        Outcome::Authenticated { session, .. } => Ok(session),
        _ => anyhow::bail!("sign-in did not create a session"),
    }
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_communities_admit_once_and_recheck_channel_access() -> Result<()> {
    use vox_protocol::community::{
        Audience, ChannelKind, CommunityAction as Action, CommunityError, CommunityResult as Reply,
        Reaction, Role,
    };

    let (root, binary, bound, mut api) = fixture().await?;
    let owner = client_at(root.path(), bound, "owner")?;
    let first = client_at(root.path(), bound, "first")?;
    let second = client_at(root.path(), bound, "second")?;
    let outbox = root.path().join("mail");
    let owner_session = register(&owner, "Owner", &outbox).await?;
    let first_session = register(&first, "First", &outbox).await?;
    let second_session = register(&second, "Second", &outbox).await?;
    let create = Action::Create {
        name: "Test community".into(),
        rules: "Welcome. Read the rules.".into(),
        client_op_id: [5; 16],
    };
    let Reply::Opened(view) = owner.community(&owner_session, create.clone()).await? else {
        anyhow::bail!("community was not created")
    };
    assert_eq!(
        owner.community(&owner_session, create.clone()).await?,
        Reply::Opened(view.clone())
    );
    let community = view.membership.id;
    let general = view
        .channels
        .iter()
        .find(|ch| ch.kind == ChannelKind::Text)
        .context("missing text channel")?
        .id;
    assert!(view.channels.iter().any(|ch| ch.kind == ChannelKind::Voice));
    let Reply::Invite(invite) = owner
        .community(
            &owner_session,
            Action::CreateInvite {
                community,
                max_uses: Some(1),
                lifetime_seconds: 600,
            },
        )
        .await?
    else {
        anyhow::bail!("invite was not created")
    };
    let code = invite.code;
    assert_eq!(
        first
            .community(&first_session, Action::PreviewInvite { code })
            .await?,
        Reply::InvitePreview {
            name: "Test community".into()
        }
    );
    let (one, two) = tokio::join!(
        first.community(&first_session, Action::Join { code }),
        second.community(&second_session, Action::Join { code }),
    );
    let (guest, session, name, outsider, outsider_session, joined) = match (one?, two?) {
        (Reply::Opened(view), Reply::Rejected(CommunityError::Unavailable)) => (
            &first,
            &first_session,
            "First",
            &second,
            &second_session,
            view,
        ),
        (Reply::Rejected(CommunityError::Unavailable), Reply::Opened(view)) => (
            &second,
            &second_session,
            "Second",
            &first,
            &first_session,
            view,
        ),
        _ => anyhow::bail!("single-use invite must admit exactly one account"),
    };
    let transfer = Action::TransferOwnership {
        community,
        username: name.into(),
    };
    assert_eq!(
        owner.community(&owner_session, transfer.clone()).await?,
        Reply::Rejected(CommunityError::RulesRequired)
    );
    let post = Action::Post {
        channel: general,
        body: "Searchable text".into(),
        reply_to: None,
        client_op_id: [7; 16],
    };
    assert_eq!(
        guest.community(session, post.clone()).await?,
        Reply::Rejected(CommunityError::RulesRequired)
    );
    guest
        .community(
            session,
            Action::AcceptRules {
                community,
                version: joined.rules_version,
            },
        )
        .await?;
    let Reply::Posted(message) = guest.community(session, post.clone()).await? else {
        anyhow::bail!("message not accepted")
    };
    assert_eq!(
        guest.community(session, post).await?,
        Reply::Posted(message)
    );
    let Reply::Messages(found) = owner
        .community(
            &owner_session,
            Action::Search {
                channel: general,
                query: "searchable".into(),
            },
        )
        .await?
    else {
        anyhow::bail!("missing search reply")
    };
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, message);
    let Reply::Opened(view) = owner
        .community(
            &owner_session,
            Action::CreateChannel {
                community,
                name: "staff".into(),
                kind: ChannelKind::Text,
                audience: Audience::Moderators,
            },
        )
        .await?
    else {
        anyhow::bail!("missing staff channel")
    };
    let staff = view
        .channels
        .iter()
        .find(|ch| ch.name == "staff")
        .context("missing private channel")?
        .id;
    assert_eq!(
        guest
            .community(
                session,
                Action::History {
                    channel: staff,
                    before: None
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    owner
        .community(
            &owner_session,
            Action::SetRole {
                community,
                username: name.into(),
                role: Role::Moderator,
            },
        )
        .await?;
    assert!(matches!(
        guest
            .community(
                session,
                Action::History {
                    channel: staff,
                    before: None
                }
            )
            .await?,
        Reply::Messages(_)
    ));

    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    assert!(
        matches!(owner.community(&owner_session,Action::Inbox).await?, Reply::Inbox(entries) if entries.len()==1 && entries[0].channel==general && entries[0].unread==1)
    );
    owner
        .community(
            &owner_session,
            Action::MarkRead {
                channel: general,
                through: message,
            },
        )
        .await?;
    assert!(
        matches!(owner.community(&owner_session,Action::Inbox).await?, Reply::Inbox(entries) if entries.is_empty())
    );
    assert!(
        matches!(guest.community(session,Action::History {channel:general,before:None}).await?,
        Reply::Messages(rows) if rows.len()==1 && rows[0].id==message)
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::Edit {
                    channel: general,
                    message,
                    body: "Edited".into()
                }
            )
            .await?,
        Reply::Updated
    );
    assert!(
        matches!(owner.community(&owner_session,Action::History {channel:general,before:None}).await?,
        Reply::Messages(rows) if rows[0].edited && rows[0].body.as_deref()==Some("Edited"))
    );
    let like = Action::SetReaction {
        channel: general,
        message,
        reaction: Reaction::Like,
        active: true,
    };
    for _ in 0..2 {
        assert!(
            matches!(owner.community(&owner_session,like.clone()).await?,Reply::Marks(marks) if marks.liked && marks.likes==1)
        );
    }
    assert!(
        matches!(guest.community(session,Action::Marks{channel:general,message}).await?,Reply::Marks(marks) if !marks.liked && marks.likes==1)
    );
    assert!(
        matches!(owner.community(&owner_session,Action::SetPinned{channel:general,message,pinned:true}).await?,Reply::Marks(marks) if marks.pinned)
    );
    assert!(
        matches!(guest.community(session,Action::Pinned{channel:general}).await?,Reply::Messages(rows) if rows.len()==1 && rows[0].id==message)
    );
    assert!(
        matches!(owner.community(&owner_session,Action::SetReaction{channel:general,message,reaction:Reaction::Like,active:false}).await?,Reply::Marks(marks) if !marks.liked && marks.likes==0)
    );
    for _ in 0..25 {
        assert!(matches!(
            owner.community(&owner_session, Action::Inbox).await?,
            Reply::Inbox(_)
        ));
    }
    owner
        .contact_privacy(
            &owner_session,
            PrivacyAction::Block {
                username: name.into(),
            },
        )
        .await?;
    assert!(
        matches!(owner.community(&owner_session,Action::History {channel:general,before:None}).await?,
        Reply::Messages(rows) if rows.len()==1 && rows[0].body.is_none())
    );
    assert!(
        matches!(owner.community(&owner_session,Action::Search {channel:general,query:"Edited".into()}).await?,
        Reply::Messages(rows) if rows.is_empty())
    );
    owner
        .contact_privacy(
            &owner_session,
            PrivacyAction::Unblock {
                username: name.into(),
            },
        )
        .await?;
    assert_eq!(
        guest
            .community(
                session,
                Action::RemoveMember {
                    community,
                    username: "Owner".into()
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Forbidden)
    );
    assert!(matches!(
        owner
            .community(
                &owner_session,
                Action::Post {
                    channel: staff,
                    body: "Staff only".into(),
                    reply_to: None,
                    client_op_id: [18; 16]
                }
            )
            .await?,
        Reply::Posted(_)
    ));
    assert!(
        matches!(guest.community(session,Action::Inbox).await?, Reply::Inbox(entries) if entries.iter().any(|entry|entry.channel==staff))
    );
    assert!(matches!(
        guest.community(session, Action::Open { community }).await?,
        Reply::Opened(view) if view.channels.iter().any(|channel| channel.id == staff)
    ));
    owner
        .community(
            &owner_session,
            Action::SetRole {
                community,
                username: name.into(),
                role: Role::Member,
            },
        )
        .await?;
    assert_eq!(
        guest
            .community(
                session,
                Action::SetPinned {
                    channel: general,
                    message,
                    pinned: false
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Forbidden)
    );
    assert!(
        matches!(guest.community(session,Action::Inbox).await?, Reply::Inbox(entries) if entries.iter().all(|entry|entry.channel!=staff))
    );
    assert!(matches!(
        guest.community(session, Action::Open { community }).await?,
        Reply::Opened(view) if view.channels.iter().all(|channel| channel.id != staff)
    ));
    let (mut guest_events, _) = guest.open_subscription().await?;
    let snapshot: AccountSnapshot = response(
        &request_reply(
            &mut guest_events,
            2,
            &GetAccountSnapshot {
                session: session.clone(),
            },
        )
        .await?,
        2,
    )?;
    for (channel, body, op) in [
        (staff, "Private after demotion", [19; 16]),
        (general, "Public after demotion", [20; 16]),
    ] {
        assert!(matches!(
            owner
                .community(
                    &owner_session,
                    Action::Post {
                        channel,
                        body: body.into(),
                        reply_to: None,
                        client_op_id: op,
                    }
                )
                .await?,
            Reply::Posted(_)
        ));
    }
    let batch: AccountEvents = response(
        &request_reply(
            &mut guest_events,
            3,
            &Resume {
                session: session.clone(),
                cursor: Some(snapshot.cursor),
            },
        )
        .await?,
        3,
    )?;
    assert_eq!(
        batch.events,
        vec![vox_protocol::AccountEvent {
            sequence: snapshot.cursor.sequence + 1,
            change: AccountChange::SocialChanged,
        }]
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::Search {
                    channel: staff,
                    query: "Private after demotion".into(),
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::History {
                    channel: staff,
                    before: None
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    let Reply::Invite(revoked) = owner
        .community(
            &owner_session,
            Action::CreateInvite {
                community,
                max_uses: None,
                lifetime_seconds: 600,
            },
        )
        .await?
    else {
        anyhow::bail!("missing second invite")
    };
    owner
        .community(
            &owner_session,
            Action::RevokeInvite {
                community,
                code: revoked.code,
            },
        )
        .await?;
    assert_eq!(
        outsider
            .community(outsider_session, Action::Join { code: revoked.code })
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    assert_eq!(
        outsider
            .community(
                outsider_session,
                Action::History {
                    channel: general,
                    before: None
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    let (a, b) = tokio::join!(
        owner.community(&owner_session, transfer.clone()),
        owner.community(&owner_session, transfer),
    );
    let denied = Reply::Rejected(CommunityError::Forbidden);
    assert!(
        matches!((a?, b?), (Reply::Updated, ref result) | (ref result, Reply::Updated) if *result == denied)
    );
    assert!(matches!(
        owner.community(&owner_session, create).await?,
        Reply::Opened(view) if view.membership.id == community && view.membership.role == Role::Moderator
    ));
    assert!(matches!(
        guest.community(session, Action::Open { community }).await?,
        Reply::Opened(view) if view.membership.role == Role::Owner
    ));
    assert_eq!(
        owner
            .community(
                &owner_session,
                Action::RemoveMember {
                    community,
                    username: name.into()
                }
            )
            .await?,
        denied
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::TransferOwnership {
                    community,
                    username: "Owner".into()
                }
            )
            .await?,
        Reply::Updated
    );
    assert_eq!(
        owner
            .community(
                &owner_session,
                Action::RemoveMember {
                    community,
                    username: name.into()
                }
            )
            .await?,
        Reply::Updated
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::History {
                    channel: general,
                    before: None
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    assert_eq!(
        guest.community(session, Action::Open { community }).await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    assert_eq!(
        guest
            .community(
                session,
                Action::Search {
                    channel: general,
                    query: "Public after demotion".into(),
                }
            )
            .await?,
        Reply::Rejected(CommunityError::Unavailable)
    );
    assert_eq!(
        guest.community(session, Action::Inbox).await?,
        Reply::Inbox(vec![])
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_direct_requests_follow_privacy_and_blocks() -> Result<()> {
    use vox_protocol::direct::{
        Decision, DirectAction as Action, DirectResult as Reply, DmPolicy, RequestState,
    };

    let (root, _, bound, _api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice")?;
    let bob = client_at(root.path(), bound, "bob")?;
    let outsider = client_at(root.path(), bound, "outsider")?;
    let mail = root.path().join("mail");
    let a = register(&alice, "Alice", &mail).await?;
    let b = register(&bob, "Bob", &mail).await?;
    let c = register(&outsider, "Outsider", &mail).await?;
    let bob_devices = bob.device_catalog("Bob", &b).await?;
    let [bob_device] = bob_devices.entries.as_slice() else {
        anyhow::bail!("expected only Bob's local device");
    };
    assert_eq!(bob_device.state, TrustState::Local);
    let request = Action::Request {
        username: "@bob".into(),
        client_op_id: [3; 16],
    };
    assert_eq!(
        alice.direct_request(&a, request.clone()).await?,
        Reply::Rejected(SocialError::Unavailable)
    );
    assert_eq!(
        bob.direct_request(&b, Action::SetPolicy(DmPolicy::AllowRequests))
            .await?,
        Reply::PolicySet
    );
    let Reply::Updated(sent) = alice.direct_request(&a, request.clone()).await? else {
        anyhow::bail!("missing chat request")
    };
    assert_eq!(sent.state, RequestState::Outgoing);
    let peer_devices = Action::PeerDevices { id: sent.id };
    assert_eq!(
        alice.direct_request(&a, peer_devices.clone()).await?,
        Reply::Rejected(SocialError::Unavailable)
    );
    assert_eq!(
        alice.direct_request(&a, request.clone()).await?,
        Reply::Updated(sent.clone())
    );
    assert!(
        matches!(bob.direct_request(&b,Action::List).await?,Reply::Directory {policy:DmPolicy::AllowRequests,requests}
        if requests.len()==1 && requests[0].state==RequestState::Incoming && requests[0].id==sent.id)
    );
    let accepted = bob
        .direct_request(
            &b,
            Action::Resolve {
                id: sent.id,
                decision: Decision::Accept,
            },
        )
        .await?;
    assert!(
        matches!(accepted,Reply::Updated(ref current) if current.state==RequestState::Accepted)
    );
    assert_eq!(
        outsider.direct_request(&c, peer_devices.clone()).await?,
        Reply::Rejected(SocialError::Unavailable)
    );
    let Reply::Updated(accepted) = alice.direct_request(&a, request.clone()).await? else {
        anyhow::bail!("missing accepted chat request");
    };
    let before = alice.peer_devices("Alice", &a, &accepted, None).await?;
    assert_eq!(before.entries.len(), 1);
    assert_eq!(before.entries[0].state, TrustState::Unverified);
    assert!(
        alice
            .peer_devices("Alice", &a, &accepted, Some(&"00".repeat(32)))
            .await
            .is_err()
    );
    let verified = alice
        .peer_devices("Alice", &a, &accepted, Some(&bob_device.fingerprint))
        .await?;
    assert_eq!(verified.entries[0].state, TrustState::Verified);
    let alice = client_at(root.path(), bound, "alice")?;
    let remembered = alice.peer_devices("Alice", &a, &accepted, None).await?;
    assert_eq!(remembered.entries[0].state, TrustState::Verified);

    let bob_second = client_at(root.path(), bound, "bob-second")?;
    let b2 = sign_in(&bob_second, "Bob").await?;
    bob_second.device_catalog("Bob", &b2).await?;
    bob_second.revoke_device("Bob", &b2, bob_device.id).await?;
    let revoked = alice.peer_devices("Alice", &a, &accepted, None).await?;
    assert!(
        revoked
            .entries
            .iter()
            .any(|entry| entry.id == bob_device.id && entry.state == TrustState::Revoked)
    );
    assert!(
        alice
            .peer_devices("Alice", &a, &accepted, Some(&bob_device.fingerprint))
            .await
            .is_err()
    );
    bob_second
        .contact_privacy(
            &b2,
            PrivacyAction::Block {
                username: "Alice".into(),
            },
        )
        .await?;
    assert!(
        matches!(alice.direct_request(&a,Action::List).await?,Reply::Directory {requests,..} if requests.is_empty())
    );
    assert_eq!(
        alice.direct_request(&a, request.clone()).await?,
        Reply::Rejected(SocialError::Unavailable)
    );
    assert_eq!(
        alice.direct_request(&a, peer_devices).await?,
        Reply::Rejected(SocialError::Unavailable)
    );
    bob_second
        .contact_privacy(
            &b2,
            PrivacyAction::Unblock {
                username: "Alice".into(),
            },
        )
        .await?;
    assert!(
        matches!(alice.direct_request(&a,request).await?,Reply::Updated(current) if current.state==RequestState::Canceled)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_direct_relay_replays_and_rechecks_device_access() -> Result<()> {
    use vox_protocol::direct::{
        Decision, DirectAction as Action, DirectResult as Reply, DmPolicy, MAX_RELAY_PACKET,
    };

    let (root, binary, bound, mut api) = fixture().await?;
    let alice = client_at(root.path(), bound, "alice-relay")?;
    let bob = client_at(root.path(), bound, "bob-relay")?;
    let mail = root.path().join("mail");
    let a = register(&alice, "Alice", &mail).await?;
    let b = register(&bob, "Bob", &mail).await?;
    let alice_devices = alice.device_catalog("Alice", &a).await?;
    let alice_id = alice_devices.entries[0].id;
    assert_eq!(
        bob.direct_request(&b, Action::SetPolicy(DmPolicy::AllowRequests))
            .await?,
        Reply::PolicySet
    );
    let Reply::Updated(request) = alice
        .direct_request(
            &a,
            Action::Request {
                username: "Bob".into(),
                client_op_id: [1; 16],
            },
        )
        .await?
    else {
        anyhow::bail!("missing chat request");
    };
    let id = request.id;
    let history = Action::RelayHistory { id, after: 0 };
    let packet = vec![0x04, 0x80, 0x00, 0xfe, 0x8a];
    let send = Action::Relay {
        id,
        client_op_id: [2; 16],
        packet: packet.clone(),
    };
    let unavailable = Reply::Rejected(SocialError::Unavailable);
    assert_eq!(alice.direct_request(&a, send.clone()).await?, unavailable);
    assert!(matches!(
        bob.direct_request(
            &b,
            Action::Resolve {
                id,
                decision: Decision::Accept
            }
        )
        .await?,
        Reply::Updated(_)
    ));
    assert_eq!(bob.direct_request(&b, history.clone()).await?, unavailable);
    let bob_devices = bob.device_catalog("Bob", &b).await?;
    let bob_id = bob_devices.entries[0].id;
    let (mut events, _) = bob.open_subscription().await?;
    let snapshot: AccountSnapshot = response(
        &request_reply(&mut events, 2, &GetAccountSnapshot { session: b.clone() }).await?,
        2,
    )?;
    let (first, retry) = tokio::join!(
        alice.direct_request(&a, send.clone()),
        alice.direct_request(&a, send.clone()),
    );
    assert_eq!(first?, Reply::RelayStored { sequence: 1 });
    assert_eq!(retry?, Reply::RelayStored { sequence: 1 });
    for (client_op_id, packet) in [
        ([2; 16], vec![0x05]),
        ([3; 16], vec![]),
        ([3; 16], vec![0x07; MAX_RELAY_PACKET + 1]),
    ] {
        assert_eq!(
            alice
                .direct_request(
                    &a,
                    Action::Relay {
                        id,
                        client_op_id,
                        packet
                    }
                )
                .await?,
            Reply::Rejected(SocialError::InvalidAction)
        );
    }
    let update: AccountEvents = response(
        &request_reply(
            &mut events,
            3,
            &Resume {
                session: b.clone(),
                cursor: Some(snapshot.cursor),
            },
        )
        .await?,
        3,
    )?;
    assert_eq!(
        update.events,
        vec![vox_protocol::AccountEvent {
            sequence: snapshot.cursor.sequence + 1,
            change: AccountChange::SocialChanged,
        }]
    );
    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    let Reply::RelayPackets(packets) = bob.direct_request(&b, history.clone()).await? else {
        anyhow::bail!("missing relay history after restart");
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].sequence, 1);
    assert_eq!(packets[0].sender_device, alice_id);
    assert_eq!(packets[0].packet, packet);
    assert_eq!(
        bob.direct_request(&b, Action::RelayHistory { id, after: 1 })
            .await?,
        Reply::RelayPackets(vec![])
    );
    let bob_second = client_at(root.path(), bound, "bob-relay-second")?;
    let b2 = sign_in(&bob_second, "Bob").await?;
    bob_second.device_catalog("Bob", &b2).await?;
    bob_second.revoke_device("Bob", &b2, bob_id).await?;
    assert!(bob.direct_request(&b, history.clone()).await.is_err());
    bob_second
        .contact_privacy(
            &b2,
            PrivacyAction::Block {
                username: "Alice".into(),
            },
        )
        .await?;
    assert_eq!(alice.direct_request(&a, send).await?, unavailable);
    assert_eq!(bob_second.direct_request(&b2, history).await?, unavailable);
    Ok(())
}

async fn presence_sample(
    socket: &mut Socket,
    id: &mut u64,
    session: &str,
) -> Result<PresenceSnapshot> {
    let value = poll_presence(socket, *id, session)
        .await?
        .context("missing presence reply")?;
    *id += 1;
    Ok(value)
}

async fn bob_status(socket: &mut Socket, id: &mut u64, session: &str) -> Result<PublicPresence> {
    let snapshot = presence_sample(socket, id, session).await?;
    let [friend] = snapshot.friends.as_slice() else {
        anyhow::bail!("expected exactly one friend")
    };
    assert_eq!(friend.username, "Bob");
    Ok(friend.status)
}

fn resolve(request_id: [u8; 16], action: Resolution) -> SocialAction {
    SocialAction::Resolve { request_id, action }
}

fn updated(result: SocialResult) -> Result<Contact> {
    match result {
        SocialResult::Updated(contact) => Ok(contact),
        other => anyhow::bail!("unexpected Friends result: {other:?}"),
    }
}

const TEST_PASSWORD: &str = "only-for-vox-resume-smoke-65!";

async fn register(client: &Client, username: &str, outbox: &Path) -> Result<String> {
    let email = format!("{}@example.test", username.to_ascii_lowercase());
    let recipient = format!("To: {email}");
    let Outcome::VerificationRequired { verification, .. } = client
        .call(Operation::Register {
            username: username.into(),
            email,
            password: TEST_PASSWORD.into(),
        })
        .await?
    else {
        anyhow::bail!("registration did not return a challenge");
    };
    let code = timeout(Duration::from_secs(8), async {
        loop {
            for entry in fs::read_dir(outbox)? {
                let entry = entry?;
                if entry.path().extension().is_some_and(|ext| ext != "tmp") {
                    let message = fs::read_to_string(entry.path())?;
                    if !message.lines().any(|line| line.trim() == recipient) {
                        continue;
                    }
                    if let Some(code) = message.lines().rev().map(str::trim).find(|line| {
                        line.len() == 6 && line.bytes().all(|byte| byte.is_ascii_digit())
                    }) {
                        return Ok::<_, anyhow::Error>(code.to_owned());
                    }
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    match client
        .call(Operation::ConfirmEmail { verification, code })
        .await?
    {
        Outcome::Authenticated { session, .. } => Ok(session),
        _ => anyhow::bail!("verification did not create a session"),
    }
}

async fn wait_for_update(
    receiver: &mut watch::Receiver<Option<AccountSnapshot>>,
) -> Result<AccountSnapshot> {
    timeout(Duration::from_secs(30), receiver.changed()).await??;
    receiver
        .borrow_and_update()
        .clone()
        .context("subscription returned no state")
}
