# LiveKit WebRTC audio transform

The local libwebrtc 0.4.2 and webrtc-sys 0.3.55 sources are from the
published crates at LiveKit commit 2811b4be194b091868ed83cca0603842179fed36.
The original license and notices accompany the sources. The Vox changes
add audio frame transform callbacks in src/frame_cryptor.rs in both crates
and in webrtc-sys/src/frame_cryptor.cpp and webrtc-sys/include/livekit/frame_cryptor.h.

The transform copies the returned bytes into the native frame. An empty
result drops the frame. The adapter does not alter the existing LiveKit
frame cryptor for Stage 1. The native WebRTC archive remains selected by
the upstream build script.
