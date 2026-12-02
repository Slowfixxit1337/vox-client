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
};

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

#[tokio::test]
#[ignore = "requires VOX_TEST_EVENTS_API and VOX_TEST_EVENTS_TLS"]
async fn wss_resume_across_disconnect_and_api_restart() -> Result<()> {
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
    let mut api = Api::start(&binary, root.path(), bound).await?;
    let client_at = |profile| {
        Client::from_options(&[
            "--server".into(),
            bound.to_string(),
            "--ca".into(),
            root.path().join("ca.pem").display().to_string(),
            "--profile-dir".into(),
            root.path().join(profile).display().to_string(),
        ])
    };
    let client = client_at("first")?;
    let second = client_at("second")?;
    let username = "resume_check";
    let session = register(&client, username, &root.path().join("mail")).await?;
    let store = client.device_store(username)?;
    let mut checkpoint = Checkpoint::load(&store)?;
    assert!(checkpoint.0.is_none());
    let mut socket = client.open_subscription().await?;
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
    let mut socket = client.open_subscription().await?;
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
    let worker_client = client.clone();
    let worker_session = session.clone();
    let worker = tokio::spawn(async move {
        worker_client
            .subscribe_devices(username, worker_session, updates)
            .await;
    });
    let current = wait_for_update(&mut receiver).await?;
    assert_eq!(Some(&current), replayed.0.as_ref());
    let id = second
        .device_catalog(username, &second_session)
        .await?
        .entries[0]
        .id;
    api.stop()?;
    let _api = Api::start(&binary, root.path(), bound).await?;
    client.revoke_device(username, &session, id).await?;
    let next = wait_for_update(&mut receiver).await?;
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

const TEST_PASSWORD: &str = "only-for-vox-resume-smoke-65!";

async fn register(client: &Client, username: &str, outbox: &Path) -> Result<String> {
    let Outcome::VerificationRequired { verification, .. } = client
        .call(Operation::Register {
            username: username.into(),
            email: format!("{username}@example.test"),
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
