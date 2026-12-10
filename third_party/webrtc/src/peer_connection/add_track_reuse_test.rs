//! node-webrtc-rust patch guard (see README-vendored.md): `add_track` reuses the
//! transceiver a remote offer created, as W3C `addTrack` does.

use std::sync::Arc;

use super::peer_connection_test::{close_pair_now, new_pair};
use super::*;
use crate::api::media_engine::{MediaEngine, MIME_TYPE_OPUS};
use crate::api::APIBuilder;
use crate::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use crate::track::track_local::track_local_static_sample::TrackLocalStaticSample;

fn audio_track(id: &str) -> Arc<dyn TrackLocal + Send + Sync> {
    Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            ..Default::default()
        },
        id.to_owned(),
        "stream".to_owned(),
    ))
}

async fn api_pair() -> Result<(RTCPeerConnection, RTCPeerConnection)> {
    let mut m = MediaEngine::default();
    m.register_default_codecs()?;
    let api = APIBuilder::new().with_media_engine(m).build();
    new_pair(&api).await
}

/// Offerer sends one sendrecv audio m-line; the answerer applies it.
async fn apply_audio_offer(
    offerer: &RTCPeerConnection,
    answerer: &RTCPeerConnection,
) -> Result<()> {
    offerer.add_track(audio_track("offer-audio")).await?;
    let offer = offerer.create_offer(None).await?;
    offerer.set_local_description(offer.clone()).await?;
    answerer.set_remote_description(offer).await?;
    Ok(())
}

fn audio_direction(sdp: &str) -> Option<&'static str> {
    let mut in_audio = false;
    for line in sdp.lines() {
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio");
            continue;
        }
        if in_audio {
            for d in ["sendrecv", "sendonly", "recvonly", "inactive"] {
                if line == format!("a={d}") {
                    return Some(d);
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn test_add_track_after_remote_offer_reuses_offered_transceiver() -> Result<()> {
    let (offerer, answerer) = api_pair().await?;
    apply_audio_offer(&offerer, &answerer).await?;
    assert_eq!(answerer.get_transceivers().await.len(), 1);

    answerer.add_track(audio_track("answer-audio")).await?;
    assert_eq!(
        answerer.get_transceivers().await.len(),
        1,
        "add_track after the offer must reuse the offered transceiver"
    );

    let answer = answerer.create_answer(None).await?;
    assert_eq!(
        audio_direction(&answer.sdp),
        Some("sendrecv"),
        "{}",
        answer.sdp
    );

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_add_track_before_remote_offer_unchanged() -> Result<()> {
    let (offerer, answerer) = api_pair().await?;
    answerer.add_track(audio_track("answer-audio")).await?;
    apply_audio_offer(&offerer, &answerer).await?;
    assert_eq!(answerer.get_transceivers().await.len(), 1);

    let answer = answerer.create_answer(None).await?;
    assert_eq!(
        audio_direction(&answer.sdp),
        Some("sendrecv"),
        "{}",
        answer.sdp
    );

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_second_add_track_same_kind_creates_new_transceiver() -> Result<()> {
    let (offerer, answerer) = api_pair().await?;
    apply_audio_offer(&offerer, &answerer).await?;

    answerer.add_track(audio_track("answer-audio-1")).await?;
    answerer.add_track(audio_track("answer-audio-2")).await?;
    assert_eq!(answerer.get_transceivers().await.len(), 2);

    close_pair_now(&offerer, &answerer).await;
    Ok(())
}

#[tokio::test]
async fn test_readd_after_remove_track_keeps_upstream_behaviour() -> Result<()> {
    let (pc, other) = api_pair().await?;
    let track = audio_track("audio");
    let sender = pc.add_track(Arc::clone(&track)).await?;
    // Negotiating records the sender's initial track id.
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer).await?;

    pc.remove_track(&sender).await?;
    // Upstream 0.17.1 behaviour, kept as is: the re-add branch matches the original
    // transceiver by initial track id, but `remove_track` emptied the sender's
    // encodings, so `replace_track` fails. The patch must not change this path:
    // the original transceiver is still the one picked (no new transceiver), and
    // the reuse branch for never-used senders is not taken (initial id is set).
    let again = pc.add_track(Arc::clone(&track)).await;
    assert!(
        matches!(again, Err(Error::ErrRTPSenderNewTrackHasIncorrectEnvelope)),
        "upstream re-add result changed: {:?}",
        again.map(|s| s.id.clone())
    );
    assert_eq!(pc.get_transceivers().await.len(), 1);
    assert!(sender.initial_track_id().is_some());

    close_pair_now(&pc, &other).await;
    Ok(())
}
