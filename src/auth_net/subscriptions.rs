use super::{Client, devices::DeviceStore};
use crate::{Socket, open_negotiated, receive_binary, response};
use anyhow::{Context, Result, ensure};
use futures_util::SinkExt;
use rand::{TryRng, rngs::SysRng};
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tokio_tungstenite::tungstenite::{self, Message as WsMessage};
use vox_protocol::{
    AccountChange, AccountEvents, AccountSnapshot, CAP_ACCOUNT_EVENTS, CAP_FRAME_E2EE,
    CAP_PRESENCE, CAP_SOCIAL, ErrorCode, GetAccountSnapshot, MINOR, Message, PresenceSnapshot,
    ProtocolError, Resume, SnapshotRequired,
    auth::{DeviceRecord, Operation, Outcome},
    decode, encode,
    presence::{PollPresence, PresenceMode},
};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

const REPLY_TIMEOUT: Duration = Duration::from_secs(20);
const INITIAL_BACKOFF: Duration = Duration::from_millis(300);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

impl Client {
    pub(crate) async fn subscribe_devices(
        &self,
        username: &str,
        session: String,
        updates: watch::Sender<Option<AccountSnapshot>>,
        presence: watch::Sender<Option<PresenceSnapshot>>,
    ) {
        let session = Zeroizing::new(session);
        tokio::select! {
            _ = updates.closed() => {}
            _ = self.subscription_loop(username, &session, &updates, &presence) => {}
        }
    }

    async fn subscription_loop(
        &self,
        username: &str,
        session: &str,
        updates: &watch::Sender<Option<AccountSnapshot>>,
        presence: &watch::Sender<Option<PresenceSnapshot>>,
    ) -> Result<()> {
        let store = self.device_store(username)?;
        let mut checkpoint = Checkpoint::load(&store).unwrap_or_default();
        let mut backoff = INITIAL_BACKOFF;
        loop {
            let result = async {
                let (mut socket, capabilities) =
                    timeout(REPLY_TIMEOUT, self.open_subscription()).await??;
                let mut id = 2;
                loop {
                    if capabilities & CAP_PRESENCE != 0 {
                        let Some(snapshot) = poll_presence(&mut socket, id, session).await? else {
                            updates.send_replace(None);
                            return Ok(());
                        };
                        presence.send_if_modified(|previous| {
                            if previous.as_ref() == Some(&snapshot) {
                                return false;
                            }
                            *previous = Some(snapshot);
                            true
                        });
                        id += 1;
                    }
                    if !checkpoint
                        .sync(&mut socket, &store, session, &mut id)
                        .await?
                    {
                        updates.send_replace(None);
                        return Ok(());
                    }
                    backoff = INITIAL_BACKOFF;
                    updates.send_if_modified(|previous| {
                        if previous == &checkpoint.0 {
                            return false;
                        }
                        previous.clone_from(&checkpoint.0);
                        true
                    });
                }
            }
            .await;
            presence.send_if_modified(|previous| previous.take().is_some());
            match result {
                Ok(()) => return Ok(()),
                Err(error) if legacy_server(&error) => return Ok(()),
                Err(_) => {
                    let jitter = SysRng.try_next_u32().unwrap_or_default() % 250;
                    sleep(backoff + Duration::from_millis(u64::from(jitter))).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    async fn open_subscription(&self) -> Result<(Socket, u64)> {
        open_negotiated(
            format!("wss://{}/v1/subscriptions", self.address.authority()),
            self.tls.clone(),
            CAP_FRAME_E2EE | CAP_ACCOUNT_EVENTS,
            CAP_SOCIAL | CAP_PRESENCE,
        )
        .await
    }

    pub(crate) async fn set_presence_mode(&self, session: &str, mode: PresenceMode) -> Result<()> {
        match self
            .call(Operation::SetPresence {
                session: session.into(),
                mode,
            })
            .await?
        {
            Outcome::PresenceSet => Ok(()),
            Outcome::Rejected { code, .. } => {
                anyhow::bail!("Vox rejected presence change: {code:?}")
            }
            _ => anyhow::bail!("unexpected Vox presence response"),
        }
    }
}

async fn poll_presence(
    socket: &mut Socket,
    id: u64,
    session: &str,
) -> Result<Option<PresenceSnapshot>> {
    let bytes = request_reply(
        socket,
        id,
        &PollPresence {
            session: session.into(),
        },
    )
    .await?;
    if session_expired(&bytes, id)? {
        return Ok(None);
    }
    let snapshot: PresenceSnapshot = response(&bytes, id)?;
    ensure!(
        snapshot.friends.len() <= 128,
        "invalid Vox presence snapshot"
    );
    Ok(Some(snapshot))
}

fn legacy_server(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<tungstenite::Error>(),
        Some(tungstenite::Error::Http(reply)) if reply.status() == 404
    )
}

#[derive(Default)]
struct Checkpoint(Option<AccountSnapshot>);

impl Checkpoint {
    fn load(store: &DeviceStore) -> Result<Self> {
        let snapshot = store
            .read_subscription()?
            .map(|bytes| response::<AccountSnapshot>(&bytes, 0))
            .transpose()?;
        if let Some(snapshot) = &snapshot {
            validate_directory(&snapshot.devices)?;
        }
        Ok(Self(snapshot))
    }

    async fn sync(
        &mut self,
        socket: &mut Socket,
        store: &DeviceStore,
        session: &str,
        id: &mut u64,
    ) -> Result<bool> {
        let request = Resume {
            session: session.into(),
            cursor: self.0.as_ref().map(|state| state.cursor),
        };
        let bytes = request_reply(socket, *id, &request).await?;
        let next = match decode(&bytes)?.kind {
            SnapshotRequired::KIND => {
                response::<SnapshotRequired>(&bytes, *id)?;
                *id += 1;
                let bytes = request_reply(
                    socket,
                    *id,
                    &GetAccountSnapshot {
                        session: session.into(),
                    },
                )
                .await?;
                if session_expired(&bytes, *id)? {
                    return Ok(false);
                }
                Some(response::<AccountSnapshot>(&bytes, *id)?)
            }
            AccountEvents::KIND => self.apply(response(&bytes, *id)?)?,
            _ if session_expired(&bytes, *id)? => return Ok(false),
            _ => anyhow::bail!("unexpected Vox subscription reply"),
        };
        if let Some(next) = next {
            validate_directory(&next.devices)?;
            // Write the projection and cursor together before acknowledging the cursor.
            store.save_subscription(&encode(MINOR, 0, &next)?)?;
            self.0 = Some(next);
        }
        *id += 1;
        Ok(true)
    }

    fn apply(&self, batch: AccountEvents) -> Result<Option<AccountSnapshot>> {
        let state = self.0.as_ref().context("missing Vox account snapshot")?;
        ensure!(
            state.cursor.stream == batch.stream,
            "unexpected Vox account stream"
        );
        let mut next = state.clone();
        for event in batch.events {
            if event.sequence <= state.cursor.sequence {
                continue;
            }
            ensure!(
                next.cursor.sequence.checked_add(1) == Some(event.sequence),
                "non-contiguous Vox event batch"
            );
            if let AccountChange::DeviceDirectoryChanged { devices } = event.change {
                validate_directory(&devices)?;
                next.devices = devices;
            }
            next.cursor.sequence = event.sequence;
        }
        Ok((next.cursor != state.cursor).then_some(next))
    }
}

async fn request_reply(
    socket: &mut Socket,
    id: u64,
    message: &impl Message,
) -> Result<tungstenite::Bytes> {
    timeout(REPLY_TIMEOUT, async {
        let frame = encode(MINOR, id, message)?;
        socket.send(WsMessage::Binary(frame.into())).await?;
        receive_binary(socket).await
    })
    .await?
}

fn session_expired(bytes: &[u8], id: u64) -> Result<bool> {
    let envelope = decode(bytes)?;
    ensure!(
        envelope.major == vox_protocol::MAJOR
            && envelope.minor == MINOR
            && envelope.request_id == id
    );
    Ok(envelope.kind == ProtocolError::KIND
        && envelope.body::<ProtocolError>()?.code == ErrorCode::Unauthenticated)
}

fn validate_directory(devices: &[DeviceRecord]) -> Result<()> {
    let ids: std::collections::HashSet<_> = devices.iter().map(|device| device.device_id).collect();
    ensure!(
        devices.len() <= 24 && devices.len() == ids.len(),
        "invalid Vox device directory"
    );
    Ok(())
}
