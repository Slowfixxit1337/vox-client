#![cfg(all(windows, feature = "webrtc"))]

use anyhow::Context;
use libwebrtc::{
    audio_frame::AudioFrame,
    audio_source::{AudioSourceOptions, native::NativeAudioSource},
    media_stream_track::MediaStreamTrack,
    native::frame_cryptor::{
        EncryptionAlgorithm, FrameCryptor, KeyDerivationAlgorithm, KeyProvider, KeyProviderOptions,
        install_audio_receiver_transform, install_audio_sender_transform,
    },
    peer_connection::{AnswerOptions, OfferOptions, PeerConnectionState},
    peer_connection_factory::{
        PeerConnectionFactory, RtcConfiguration, native::PeerConnectionFactoryExt,
    },
    rtp_transceiver::{RtpTransceiverDirection, RtpTransceiverInit},
    video_source::{VideoResolution, native::NativeVideoSource},
};
use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};
use vox_client::sframe::{Receiver, Sender};

#[tokio::test]
async fn native_factory_builds_signaling_with_frame_cryptors() {
    let factory = PeerConnectionFactory::default();
    let peer = factory
        .create_peer_connection(RtcConfiguration::default())
        .unwrap();
    let provider = KeyProvider::new(KeyProviderOptions {
        shared_key: false,
        ratchet_window_size: 0,
        ratchet_salt: b"vox-synthetic-fixture".to_vec(),
        failure_tolerance: -1,
        key_ring_size: 1,
        key_derivation_algorithm: KeyDerivationAlgorithm::HKDF,
    });
    assert!(provider.set_key("fixture".into(), 0, vec![1; 32]));

    let mut cryptors = Vec::new();
    for (label, audio) in [
        ("mic", true),
        ("share-video", false),
        ("share-audio", true),
        ("camera", false),
    ] {
        // The native sender constructor requires a track. Keep synthetic
        // sources disabled and the SDP unapplied until transforms are ready.
        let track: MediaStreamTrack = if audio {
            factory
                .create_audio_track(
                    label,
                    NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 20),
                )
                .into()
        } else {
            factory
                .create_video_track(
                    label,
                    NativeVideoSource::new_encoded(VideoResolution {
                        width: 640,
                        height: 360,
                    }),
                )
                .into()
        };
        track.set_enabled(false);
        let transceiver = peer
            .add_transceiver(
                track,
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendRecv,
                    stream_ids: vec![],
                    send_encodings: vec![],
                },
            )
            .unwrap();
        let sender = FrameCryptor::new_for_rtp_sender(
            &factory,
            "fixture".into(),
            EncryptionAlgorithm::AesGcm,
            provider.clone(),
            transceiver.sender(),
        );
        let receiver = FrameCryptor::new_for_rtp_receiver(
            &factory,
            "fixture".into(),
            EncryptionAlgorithm::AesGcm,
            provider.clone(),
            transceiver.receiver(),
        );
        for cryptor in [&sender, &receiver] {
            cryptor.set_key_index(0);
            cryptor.set_enabled(true);
            assert!(cryptor.enabled());
        }
        cryptors.push((sender, receiver));
    }
    let offer = peer
        .create_offer(OfferOptions::default())
        .await
        .unwrap()
        .to_string();
    assert_eq!(
        offer
            .lines()
            .filter(|line| line.starts_with("m=audio "))
            .count(),
        2
    );
    assert_eq!(
        offer
            .lines()
            .filter(|line| line.starts_with("m=video "))
            .count(),
        2
    );
    assert_eq!(cryptors.len(), 4);
    peer.close();
}

#[tokio::test]
async fn native_opus_uses_sframe_before_delivery_to_decoder() -> anyhow::Result<()> {
    let factory = PeerConnectionFactory::default();
    factory.set_adm_recording_enabled(false);
    factory.set_adm_playout_enabled(true);
    for seed in [17, 18] {
        let a = factory.create_peer_connection(RtcConfiguration::default())?;
        let b = factory.create_peer_connection(RtcConfiguration::default())?;
        let (a_send, mut from_a) = mpsc::unbounded_channel();
        let (b_send, mut from_b) = mpsc::unbounded_channel();
        a.on_ice_candidate(Some(Box::new(move |candidate| {
            let _ = a_send.send(candidate);
        })));
        b.on_ice_candidate(Some(Box::new(move |candidate| {
            let _ = b_send.send(candidate);
        })));
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0);
        let track: MediaStreamTrack = factory
            .create_audio_track("sframe-test", source.clone())
            .into();
        track.set_enabled(false);
        let sender = a.add_transceiver(
            track.clone(),
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::SendOnly,
                stream_ids: vec![],
                send_encodings: vec![],
            },
        )?;
        let key = [seed; 16];
        let encryption = Mutex::new(Sender::new(&key, 1)?);
        let decryption = Mutex::new(Receiver::new(&key, 1)?);
        let decoded = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::clone(&dropped);
        assert!(install_audio_sender_transform(
            &sender.sender(),
            move |packet| {
                // Deliberately drop the first frames as if no key were available.
                if attempts.fetch_add(1, Ordering::Relaxed) < 3 {
                    return None;
                }
                encryption.lock().ok()?.seal(b"", packet).ok()
            }
        ));
        let received = Arc::clone(&decoded);
        let inbound = Arc::new(AtomicUsize::new(0));
        let receiver_attempts = Arc::clone(&inbound);
        let offer = a.create_offer(OfferOptions::default()).await?;
        a.set_local_description(offer.clone()).await?;
        b.set_remote_description(offer).await?;
        let receiver = b
            .transceivers()
            .into_iter()
            .find(|transceiver| transceiver.mid().is_some())
            .context("Offer did not create an audio receiver")?;
        assert!(install_audio_receiver_transform(
            &receiver.receiver(),
            move |packet| {
                receiver_attempts.fetch_add(1, Ordering::Relaxed);
                let clear = decryption.lock().ok()?.open(b"", packet).ok()?;
                received.fetch_add(1, Ordering::Relaxed);
                Some(clear)
            }
        ));

        let answer = b.create_answer(AnswerOptions::default()).await?;
        b.set_local_description(answer.clone()).await?;
        a.set_remote_description(answer).await?;
        timeout(Duration::from_secs(8), async {
            while a.connection_state() != PeerConnectionState::Connected
                || b.connection_state() != PeerConnectionState::Connected
            {
                while let Ok(candidate) = from_a.try_recv() {
                    b.add_ice_candidate(candidate).await?;
                }
                while let Ok(candidate) = from_b.try_recv() {
                    a.add_ice_candidate(candidate).await?;
                }
                sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| {
            format!(
                "ICE did not connect: {:?}, {:?}",
                a.connection_state(),
                b.connection_state()
            )
        })??;
        track.set_enabled(true);
        let samples: Vec<_> = (0..480)
            .map(|i| if i % 48 < 24 { 2500 } else { -2500 })
            .collect();
        let frame = AudioFrame {
            data: Cow::Borrowed(&samples),
            sample_rate: 48_000,
            num_channels: 1,
            samples_per_channel: 480,
        };
        timeout(Duration::from_secs(8), async {
            while decoded.load(Ordering::Relaxed) < 3 {
                source.capture_frame(&frame).await?;
                sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| {
            format!(
                "No authenticated Opus frames: {} sender callbacks, {} receiver callbacks, {} receiver decryptions",
                dropped.load(Ordering::Relaxed),
                inbound.load(Ordering::Relaxed),
                decoded.load(Ordering::Relaxed)
            )
        })??;
        assert!(dropped.load(Ordering::Relaxed) >= 6);
        track.set_enabled(false);
        a.close();
        b.close();
        drop(sender);
        drop(receiver);
        drop(a);
        drop(b);
        timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&decoded) != 1 || Arc::strong_count(&dropped) != 1 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("Native audio transform retained its Rust callback after peer teardown")?;
    }
    factory.set_adm_playout_enabled(false);
    Ok(())
}
