use super::*;
use crate::{
    EXCHANGE_TIMEOUT, Socket, exchange,
    media::create_offer,
    open,
    voice::{AudioDevices, AudioSelection, PlatformAudio},
};
use libwebrtc::{
    MediaType,
    media_stream_track::MediaStreamTrack,
    peer_connection::{PeerConnection, PeerConnectionState},
    peer_connection_factory::{
        PeerConnectionFactory, RtcConfiguration, native::PeerConnectionFactoryExt,
    },
    rtp_transceiver::{RtpTransceiverDirection, RtpTransceiverInit},
    session_description::{SdpType, SessionDescription},
};
use std::{collections::BTreeMap, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::{interval, timeout},
};
use vox_client::{
    sframe::VoiceFrameProtection,
    voice_mls::{DeviceId, Membership},
};
use vox_protocol::{
    AttachMedia, CAP_FRAME_E2EE, CAP_SFU_TRANSPORT, CAP_VOICE_MLS, GetTransportState, IceCandidate,
    JoinRoom, Message, PublishVoiceMls, ReadVoiceMls, RoomJoined, SdpAnswer, SdpOffer, Track,
    TransportState, VoiceMlsPage, VoiceMlsPublished,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VoiceStatus {
    Connecting,
    WaitingForKeys,
    Connected { generation: u64, epoch: u64 },
    Reconnecting,
}

#[derive(Clone, Copy)]
pub(crate) enum VoiceTarget {
    Channel([u8; 16]),
    Call([u8; 16]),
}

struct NativePeer(PeerConnection);
impl Drop for NativePeer {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct Signaling {
    socket: Socket,
    next: u64,
}

impl Signaling {
    async fn request<M: Message, R: Message>(&mut self, message: &M) -> Result<R> {
        let id = self.next;
        self.next += 1;
        timeout(EXCHANGE_TIMEOUT, exchange(&mut self.socket, id, message))
            .await
            .context("Voice signaling timed out")?
    }

    async fn publish(&mut self, generation: u64, packet: Vec<u8>) -> Result<()> {
        let _: VoiceMlsPublished = self
            .request(&PublishVoiceMls { generation, packet })
            .await?;
        Ok(())
    }
}

impl Client {
    pub(crate) async fn run_voice(
        &self,
        owner: &str,
        session: &str,
        target: VoiceTarget,
        status: watch::Sender<VoiceStatus>,
        muted: watch::Receiver<bool>,
        mut selection: watch::Receiver<AudioSelection>,
        audio_status: watch::Sender<AudioDevices>,
    ) -> Result<()> {
        let identity = self.device_store(owner)?.identity()?;
        self.ensure_device_registered(owner, session).await?;
        let verified = self.voice_keys(owner, session, &identity).await?;
        let mut generation = None;
        let delays = [300, 600, 1200, 2400];
        let mut retries = 0;
        loop {
            let previous = generation;
            let result = self
                .voice_connection(
                    &identity,
                    session,
                    target,
                    &verified,
                    &status,
                    &muted,
                    &mut selection,
                    &audio_status,
                    &mut generation,
                )
                .await;
            let Err(error) = result else { return Ok(()) };
            if generation.is_none() {
                return Err(error);
            }
            if previous != generation {
                retries = 0;
            }
            let Some(delay) = delays.get(retries) else {
                return Err(error);
            };
            retries += 1;
            status.send_replace(VoiceStatus::Reconnecting);
            tokio::time::sleep(Duration::from_millis(*delay)).await;
        }
    }

    async fn voice_keys(
        &self,
        owner: &str,
        session: &str,
        local: &Identity,
    ) -> Result<BTreeMap<DeviceId, [u8; 32]>> {
        let mut verified = BTreeMap::from([(local.id, local.public_key())]);
        let DirectResult::Directory { requests, .. } =
            self.direct_request(session, DirectAction::List).await?
        else {
            bail!("Could not load verified voice peers")
        };
        for request in requests
            .into_iter()
            .filter(|request| request.state == RequestState::Accepted)
        {
            let DirectResult::PeerDevices { username, devices } = self
                .direct_request(session, DirectAction::PeerDevices { id: request.id })
                .await?
            else {
                continue;
            };
            ensure!(username == request.username, "Voice peer identity changed");
            let store = self.peer_device_store(owner, &username)?;
            for device in devices.into_iter().filter(|device| !device.revoked) {
                if store.read_pin(device.device_id)?
                    == Some(fingerprint(
                        &username,
                        &device.device_id,
                        &device.public_key,
                    ))
                {
                    verified.insert(device.device_id, device.public_key);
                }
            }
        }
        Ok(verified)
    }

    async fn voice_connection(
        &self,
        identity: &Identity,
        session: &str,
        target: VoiceTarget,
        verified: &BTreeMap<DeviceId, [u8; 32]>,
        status: &watch::Sender<VoiceStatus>,
        muted: &watch::Receiver<bool>,
        selection: &mut watch::Receiver<AudioSelection>,
        audio_status: &watch::Sender<AudioDevices>,
        last_generation: &mut Option<u64>,
    ) -> Result<()> {
        let url = format!("wss://{}/v1/voice", self.address.authority());
        let socket = timeout(
            EXCHANGE_TIMEOUT,
            open(
                url.clone(),
                self.tls.clone(),
                CAP_FRAME_E2EE | CAP_SFU_TRANSPORT | CAP_VOICE_MLS,
            ),
        )
        .await??;
        let mut signaling = Signaling { socket, next: 2 };
        let (channel, room_id) = match target {
            VoiceTarget::Channel(id) => (id, hex::encode(id)),
            VoiceTarget::Call(id) => (id, format!("call:{}", hex::encode(id))),
        };
        let room: RoomJoined = signaling
            .request(&JoinRoom {
                room: room_id,
                device: hex::encode(identity.id),
                credential: session.into(),
            })
            .await?;
        let generation = room.generation;
        ensure!(
            room.sfu_url == url && room.allowed_tracks == [Track::Mic] && generation != 0,
            "Invalid voice room admission"
        );
        ensure!(
            *last_generation != Some(generation),
            "Waiting for a fresh voice generation"
        );

        let factory = PeerConnectionFactory::default();
        let audio = PlatformAudio::prepare(&factory)?;
        let mut devices = AudioDevices::default();
        let requested = selection.borrow_and_update().clone();
        audio.select(&requested, &mut devices, true);
        audio_status.send_replace(devices.clone());
        let peer = NativePeer(factory.create_peer_connection(RtcConfiguration::default())?);
        let track: MediaStreamTrack = factory.create_device_audio_track("vox-voice").into();
        track.set_enabled(false);
        let (candidates, mut pending) = mpsc::channel(64);
        peer.0.on_ice_candidate(Some(Box::new(move |candidate| {
            let _ = candidates.try_send(IceCandidate {
                generation,
                mid: candidate.sdp_mid(),
                candidate: candidate.to_string(),
            });
        })));
        let codecs: Vec<_> = factory
            .get_rtp_sender_capabilities(MediaType::Audio)
            .codecs
            .into_iter()
            .filter(|codec| codec.mime_type.eq_ignore_ascii_case("audio/opus"))
            .collect();
        ensure!(!codecs.is_empty(), "Opus is unavailable");
        let protection = VoiceFrameProtection::pending();
        let directions = |direction| RtpTransceiverInit {
            direction,
            stream_ids: vec![],
            send_encodings: vec![],
        };
        let sender = peer
            .0
            .add_transceiver(track.clone(), directions(RtpTransceiverDirection::SendOnly))?;
        sender.set_codec_preferences(codecs.clone())?;
        protection.protect_sender(&sender.sender())?;
        for _ in 0..3 {
            let receiver = peer.0.add_transceiver_for_media(
                MediaType::Audio,
                directions(RtpTransceiverDirection::RecvOnly),
            )?;
            receiver.set_codec_preferences(codecs.clone())?;
            protection.protect_receiver(&receiver.receiver())?;
        }
        let offer = create_offer(&peer.0).await?;
        let sdp = offer.to_string();
        peer.0.set_local_description(offer).await?;
        let answer: SdpAnswer = signaling
            .request(&AttachMedia {
                ticket: room.ticket,
                offer: SdpOffer { generation, sdp },
            })
            .await?;
        ensure!(
            answer.generation == generation,
            "Voice answer changed generation"
        );
        let bundle = answer
            .sdp
            .lines()
            .find_map(|line| line.strip_prefix("a=group:BUNDLE "))
            .and_then(|line| line.split_ascii_whitespace().next())
            .map(str::to_owned);
        peer.0
            .set_remote_description(SessionDescription::parse(&answer.sdp, SdpType::Answer)?)
            .await?;
        status.send_replace(VoiceStatus::WaitingForKeys);
        let mut membership: Option<Membership> = None;
        let mut current_roster = Vec::new();
        let mut keyed = None;
        let mut recording = false;
        let mut tick = interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = status.closed() => return Ok(()),
                Ok(()) = selection.changed() => {
                    let requested = selection.borrow_and_update().clone();
                    audio.select(&requested, &mut devices, false);
                    if recording {
                        track.set_enabled(devices.mic_running);
                    }
                    audio_status.send_replace(devices.clone());
                }
                candidate = pending.recv() => {
                    let candidate = candidate.context("Voice ICE channel closed")?;
                    if bundle.as_ref().is_none_or(|mid| candidate.mid == *mid) {
                        let _: TransportState = signaling.request(&candidate).await?;
                    }
                }
                _ = tick.tick() => {
                    let page: VoiceMlsPage = signaling.request(&ReadVoiceMls {
                        generation, after: membership.as_ref().map_or(0, Membership::cursor),
                    }).await?;
                    if page.participants != current_roster {
                        track.set_enabled(false);
                        audio.set_recording(false);
                        devices.mic_running = false;
                        recording = false;
                        status.send_replace(VoiceStatus::WaitingForKeys);
                        keyed = None;
                        current_roster.clone_from(&page.participants);
                    }
                    if membership.is_none() {
                        let leader = *page.participants.first().context("Missing voice leader")?;
                        let (state, advertisement) = Membership::new(channel, generation, identity.id, leader, verified.clone(), identity)?;
                        if !advertisement.is_empty() { signaling.publish(generation, advertisement).await?; }
                        membership = Some(state);
                    }
                    let membership = membership.as_mut().unwrap();
                    membership.receive(&page)?;
                    if let Some(commit) = membership.stage_add(&page.participants, identity)? {
                        signaling.publish(generation, commit).await?;
                        membership.confirm_add()?;
                    }
                    if let Some((epoch, keys)) = membership.export(&page.participants)? {
                        protection.replace_epoch(keys)?;
                        *last_generation = Some(generation);
                        keyed = Some(epoch);
                    }
                    let transport: TransportState = signaling.request(&GetTransportState { generation }).await?;
                    let peer_state = peer.0.connection_state();
                    ensure!(transport.generation == generation && !matches!(peer_state, PeerConnectionState::Failed | PeerConnectionState::Closed),
                        "Voice transport disconnected");
                    if let Some(epoch) = keyed
                        && transport.connected && peer_state == PeerConnectionState::Connected {
                        let connected = VoiceStatus::Connected { generation, epoch };
                        if *status.borrow() != connected {
                            if !audio.start_playout() {
                                devices.error = Some("Could not start audio output.");
                                audio_status.send_replace(devices.clone());
                            }
                            status.send_replace(connected);
                        }
                        let enabled = !*muted.borrow();
                        if recording != enabled {
                            recording = enabled;
                            let started = audio.set_recording(enabled);
                            devices.mic_running = enabled && started;
                            track.set_enabled(enabled && started);
                            if !started {
                                devices.error = Some("Could not start microphone. Check Windows permissions and the selected input.");
                                audio_status.send_replace(devices.clone());
                            }
                        }
                    } else if recording {
                        track.set_enabled(false);
                        audio.set_recording(false);
                        devices.mic_running = false;
                        recording = false;
                    }
                }
            }
        }
    }
}
