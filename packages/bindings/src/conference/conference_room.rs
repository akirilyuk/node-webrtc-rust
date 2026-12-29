//! ConferenceRoom NAPI bindings.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use napi::bindgen_prelude::*;
use napi::threadsafe_function::ThreadSafeCallContext;
use napi::{JsFunction, JsObject};
use napi_derive::napi;
use node_webrtc_rust_conference::{Room, SignalingMessage};
use tokio::sync::{mpsc, Mutex, OwnedMutexGuard};

use crate::conference::events::{create_event_callback, wire_event_channel};
use crate::conference::types::{
    conference_err, JsMixingEnabledChangedEvent, JsMuteOptions, JsParticipantEvent,
    JsParticipantInfo, JsParticipantKickedEvent, JsParticipantMutedEvent, JsRoomErrorEvent,
};

struct RoomEventState {
    subscribed: bool,
    participant_joined:
        Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::ParticipantJoined>>,
    participant_left: Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::ParticipantLeft>>,
    participant_kicked:
        Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::ParticipantKicked>>,
    participant_muted:
        Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::ParticipantMuted>>,
    mixing_enabled_changed:
        Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::MixingEnabledChanged>>,
    error: Option<mpsc::UnboundedReceiver<node_webrtc_rust_conference::RoomError>>,
}

impl RoomEventState {
    fn new() -> Self {
        Self {
            subscribed: false,
            participant_joined: None,
            participant_left: None,
            participant_kicked: None,
            participant_muted: None,
            mixing_enabled_changed: None,
            error: None,
        }
    }

    fn subscribe(&mut self, room: &mut Room) {
        if self.subscribed {
            return;
        }

        let events = room.subscribe_events();
        self.participant_joined = Some(events.participant_joined);
        self.participant_left = Some(events.participant_left);
        self.participant_kicked = Some(events.participant_kicked);
        self.participant_muted = Some(events.participant_muted);
        self.mixing_enabled_changed = Some(events.mixing_enabled_changed);
        self.error = Some(events.error);
        self.subscribed = true;
    }
}

/// One conference room with participant and mixing controls.
#[napi]
pub struct JsConferenceRoom {
    room_id: String,
    inner: Arc<Mutex<Room>>,
    events: Arc<Mutex<RoomEventState>>,
}

impl JsConferenceRoom {
    pub(crate) fn new(room_id: String, inner: Arc<Mutex<Room>>) -> Self {
        Self {
            room_id,
            inner,
            events: Arc::new(Mutex::new(RoomEventState::new())),
        }
    }
}

/// Takes the place at the room lock now, on the calling thread, and returns the future that
/// waits for the guard. Tokio's mutex hands the lock out in the order of the first poll, so
/// calls on one room run in call order even when the caller does not await them. The calls were
/// serialised by this lock before, so nothing new can block.
fn enqueue_lock(
    room: &Arc<Mutex<Room>>,
) -> impl std::future::Future<Output = OwnedMutexGuard<Room>> + Send + 'static {
    let mut lock = Box::pin(Arc::clone(room).lock_owned());
    let mut cx = Context::from_waker(Waker::noop());
    // A pending first poll keeps the place in the queue; the real waker is set by the next poll.
    let ready = match lock.as_mut().poll(&mut cx) {
        Poll::Ready(guard) => Some(guard),
        Poll::Pending => None,
    };
    async move {
        match ready {
            Some(guard) => guard,
            None => lock.await,
        }
    }
}

#[napi]
impl JsConferenceRoom {
    /// Returns participant summaries for admin/list APIs.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<Array<JsParticipantInfo>>")]
    pub fn list_participants(&self, env: Env) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move {
                let room = lock.await;
                Ok(room
                    .list_participants()
                    .into_iter()
                    .map(JsParticipantInfo::from)
                    .collect::<Vec<_>>())
            },
            |_env, participants| Ok(participants),
        )
    }

    /// Mutes a participant globally or for one listener.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn mute_participant(
        &self,
        env: Env,
        target_id: String,
        options: JsMuteOptions,
    ) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move {
                lock.await
                    .mute_participant(
                        &target_id,
                        options.scope.into(),
                        options.listener_id.as_deref(),
                    )
                    .await
                    .map_err(conference_err)
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// Unmutes a participant globally or for one listener.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn unmute_participant(
        &self,
        env: Env,
        target_id: String,
        options: JsMuteOptions,
    ) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move {
                lock.await
                    .unmute_participant(
                        &target_id,
                        options.scope.into(),
                        options.listener_id.as_deref(),
                    )
                    .await
                    .map_err(conference_err)
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// Enables or disables room-wide mixing.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_mixing_enabled(&self, env: Env, enabled: bool) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_set_mixing_enabled(enabled), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_set_mixing_enabled(
        &self,
        enabled: bool,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let lock = enqueue_lock(&self.inner);
        async move {
            lock.await.set_mixing_enabled(enabled).await;
            Ok(())
        }
    }

    /// Returns whether room-wide mixing is enabled.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<boolean>")]
    pub fn is_mixing_enabled(&self, env: Env) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move { Ok(lock.await.mixing_enabled().await) },
            |_env, enabled| Ok(enabled),
        )
    }

    /// Removes a participant with an optional kick reason.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn kick_participant(
        &self,
        env: Env,
        participant_id: String,
        reason: Option<String>,
    ) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move {
                lock.await
                    .kick_participant(&participant_id, reason.as_deref())
                    .await
                    .map_err(conference_err)
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// Routes a JSON signaling payload through the room.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<string>")]
    pub fn handle_signaling_message(&self, env: Env, json: String) -> Result<JsObject> {
        // Invalid JSON rejects at once and takes no place in the queue.
        let queued = SignalingMessage::from_json(&json)
            .map_err(conference_err)
            .map(|msg| (msg, enqueue_lock(&self.inner)));
        env.execute_tokio_future(
            async move {
                let (msg, lock) = queued?;
                let responses = lock
                    .await
                    .handle_signaling(msg)
                    .await
                    .map_err(conference_err)?;
                serde_json::to_string(&responses).map_err(|err| {
                    Error::from_reason(format!("failed to serialize signaling response: {err}"))
                })
            },
            |_env, response| Ok(response),
        )
    }

    /// Closes all participants and clears room state.
    /// Calls on one room take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn close(&self, env: Env) -> Result<JsObject> {
        let lock = enqueue_lock(&self.inner);
        env.execute_tokio_future(
            async move { lock.await.close().await.map_err(conference_err) },
            |env, ()| env.get_undefined(),
        )
    }

    /// Registers a callback for participant joined events.
    #[napi]
    pub fn set_on_participant_joined(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events
            .participant_joined
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::ParticipantJoined>| {
                Ok(vec![JsParticipantEvent {
                    room_id: room_id.clone(),
                    participant_id: ctx.value.participant_id,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }

    /// Registers a callback for participant left events.
    #[napi]
    pub fn set_on_participant_left(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events
            .participant_left
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::ParticipantLeft>| {
                Ok(vec![JsParticipantEvent {
                    room_id: room_id.clone(),
                    participant_id: ctx.value.participant_id,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }

    /// Registers a callback for participant kicked events.
    #[napi]
    pub fn set_on_participant_kicked(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events
            .participant_kicked
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::ParticipantKicked>| {
                Ok(vec![JsParticipantKickedEvent {
                    room_id: room_id.clone(),
                    participant_id: ctx.value.participant_id,
                    reason: ctx.value.reason,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }

    /// Registers a callback for participant muted events.
    #[napi]
    pub fn set_on_participant_muted(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events
            .participant_muted
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::ParticipantMuted>| {
                Ok(vec![JsParticipantMutedEvent {
                    room_id: room_id.clone(),
                    target_id: ctx.value.target_id,
                    scope: ctx.value.scope.into(),
                    listener_id: ctx.value.listener_id,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }

    /// Registers a callback for mixing enabled changes.
    #[napi]
    pub fn set_on_mixing_enabled_changed(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events
            .mixing_enabled_changed
            .take()
            .expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::MixingEnabledChanged>| {
                Ok(vec![JsMixingEnabledChangedEvent {
                    room_id: room_id.clone(),
                    enabled: ctx.value.enabled,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }

    /// Registers a callback for room error events.
    #[napi]
    pub fn set_on_error(&self, env: Env, callback: JsFunction) -> Result<()> {
        let room_id = self.room_id.clone();
        let mut events = self.events.blocking_lock();
        events.subscribe(&mut self.inner.blocking_lock());
        let rx = events.error.take().expect("event receivers initialized");
        let tsfn = create_event_callback(
            &env,
            callback,
            move |ctx: ThreadSafeCallContext<node_webrtc_rust_conference::RoomError>| {
                Ok(vec![JsRoomErrorEvent {
                    room_id: Some(room_id.clone()),
                    message: ctx.value.message,
                    code: ctx.value.code,
                }])
            },
        )?;
        wire_event_channel(rx, tsfn);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_webrtc_rust_conference::RoomConfig;

    fn room() -> (JsConferenceRoom, Arc<Mutex<Room>>) {
        let inner = Arc::new(Mutex::new(Room::new("order", RoomConfig::default())));
        (
            JsConferenceRoom::new("order".into(), Arc::clone(&inner)),
            inner,
        )
    }

    /// The room lock is held by the test while both calls are made and polled once, the second
    /// call first. The call made first must still run first.
    #[tokio::test]
    async fn unawaited_mixing_toggles_apply_in_call_order() {
        let (js, inner) = room();
        let held = inner.lock().await;
        let f1 = js.ordered_set_mixing_enabled(false);
        let f2 = js.ordered_set_mixing_enabled(true);
        let (mut f1, mut f2) = (Box::pin(f1), Box::pin(f2));
        let mut cx = Context::from_waker(Waker::noop());
        // The polls run in the wrong order: only the call order can put `f1` first.
        assert!(f2.as_mut().poll(&mut cx).is_pending());
        assert!(f1.as_mut().poll(&mut cx).is_pending());
        drop(held);
        let (r1, r2) = tokio::join!(f1, f2);
        r1.unwrap();
        r2.unwrap();
        assert!(
            inner.lock().await.mixing_enabled().await,
            "the second call must win"
        );
    }
}
