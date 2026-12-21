//! Per-listener mix graph with mute matrix, exclude-self routing, and positional pan.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::bus::MixBus;
use crate::elastic::{
    merge_pair, push_accounting, AccountingEntry, AccountingReason, AccountingSeqs,
    ElasticFrameQueue, SourceStats,
};
use crate::frame::{self, Frame, FRAME_MS};
use crate::otel::{record_mix_frames, MixFrameOutcome};
use crate::spatial::{
    apply_pan_gains, pan_frame_with_placement, pan_gains_placement, pan_gains_positional,
    ClientPose, DistanceParams, MixPlacement,
};

/// Participant or listener identifier.
pub type ParticipantId = String;

/// Longest catch-up after a late render (in 20 ms ticks); beyond it the media clock resyncs.
const MAX_CATCHUP_TICKS: u64 = 8;

/// Ticks of per-source output kept so a listener that renders late can still hear every
/// frame in order (it advances one tick per render until it has caught up).
///
/// A listener trails the clock by up to `MAX_CATCHUP_TICKS` plus the ticks it renders early
/// (`behind`), and merging reads one tick further back. A render whose next unheard tick is
/// older than this skips to the oldest tick still held, counted as `listener_skipped`.
const HISTORY_TICKS: usize = 2 * MAX_CATCHUP_TICKS as usize + 2;

/// Which history ticks one listener render hears (see `MixGraph::next_listener_step`).
#[derive(Debug, Clone, Copy)]
enum ListenerStep {
    /// One tick, `lag` ticks behind the newest.
    Single { lag: u64 },
    /// No new tick for this render: the last heard tick (at `lag`) again, counted as
    /// `listener_repeated`.
    Repeated { lag: u64 },
    /// Two consecutive ticks merged into one frame, catching up by one tick.
    Merged { older_lag: u64, newer_lag: u64 },
    /// Jumped forward to the tick at `lag` (the newest, the oldest still held, or beyond the
    /// history, which renders silence); `skipped` popped ticks were not heard.
    Skipped { lag: u64, skipped: u64 },
}

/// One processed media tick of a source: its frame and the push seqs it consumed.
#[derive(Debug)]
struct HistoryTick {
    frame: Frame,
    /// First push seq consumed by this tick (`None` for concealment or silence).
    lo_seq: Option<u64>,
    /// Highest push seq consumed by the source up to this tick (cumulative, see
    /// [`crate::elastic::PoppedFrame::hi_seq`]).
    hi_seq: Option<u64>,
}

impl HistoryTick {
    /// Highest push seq consumed before this tick.
    fn hi_before(&self) -> Option<u64> {
        match self.lo_seq {
            Some(lo) => lo.checked_sub(1),
            None => self.hi_seq,
        }
    }
}

/// Test accounting of one listener for one source (see [`MixGraph::accounting_log`]).
#[derive(Debug, Default)]
struct ListenerAccounting {
    /// Highest push seq at or before the last tick this listener heard of the source.
    heard_hi: Option<u64>,
    /// Pushed frames this listener did not hear on its own (bounded ring).
    log: VecDeque<AccountingEntry>,
}

/// One mix source: an elastic queue plus the frames chosen for the latest media ticks.
#[derive(Debug)]
struct SourceSlot {
    queue: ElasticFrameQueue,
    /// Output of the most recent ticks, newest last; every listener rendering in a tick
    /// mixes the same entry.
    history: VecDeque<HistoryTick>,
    /// Per-listener test accounting, keyed by listener.
    listeners: HashMap<ParticipantId, ListenerAccounting>,
    /// Popped frames merged into one output frame for a late listener (summed over listeners).
    listener_catchup_compressed: u64,
    /// Popped frames a listener jumped over (summed over listeners).
    listener_skipped: u64,
    /// Renders with no new tick that repeated the last heard tick (summed over listeners).
    listener_repeated: u64,
}

impl SourceSlot {
    fn new(accounting: bool) -> Self {
        let mut queue = ElasticFrameQueue::new();
        queue.set_accounting(accounting);
        Self {
            queue,
            history: VecDeque::with_capacity(HISTORY_TICKS),
            listeners: HashMap::new(),
            listener_catchup_compressed: 0,
            listener_skipped: 0,
            listener_repeated: 0,
        }
    }

    /// Tick processed `lag` ticks ago (0 = the latest tick), if still held.
    fn tick_at_lag(&self, lag: u64) -> Option<&HistoryTick> {
        usize::try_from(lag)
            .ok()
            .and_then(|lag| self.history.len().checked_sub(1 + lag))
            .and_then(|idx| self.history.get(idx))
    }

    /// Frame played `lag` ticks ago (0 = the latest tick); silence when not recorded.
    fn frame_at_lag(&self, lag: u64) -> Frame {
        self.tick_at_lag(lag)
            .map(|t| t.frame.clone())
            .unwrap_or_else(frame::silence_frame)
    }

    /// Records what `listener_id` did not hear on its own in this render's `step`
    /// (test accounting; one `heard_hi` store per render, a ring push only on a merge or skip).
    fn account(&mut self, listener_id: &str, step: ListenerStep) {
        let entry = match step {
            ListenerStep::Repeated { .. } => return,
            ListenerStep::Single { lag } => {
                let hi = self.tick_at_lag(lag).and_then(|t| t.hi_seq);
                if let Some(acc) = self.listener_mut(listener_id) {
                    acc.heard_hi = hi.or(acc.heard_hi);
                }
                return;
            }
            ListenerStep::Merged {
                older_lag,
                newer_lag,
            } => {
                let older = self
                    .tick_at_lag(older_lag)
                    .and_then(|t| t.lo_seq.and(t.hi_seq));
                let newer_tick = self.tick_at_lag(newer_lag);
                let newer = newer_tick.and_then(|t| t.lo_seq);
                let hi = newer_tick.and_then(|t| t.hi_seq);
                let pair = match (older, newer) {
                    (Some(older), Some(newer)) => Some((older, newer)),
                    (Some(s), None) | (None, Some(s)) => Some((s, s)),
                    (None, None) => None,
                };
                let acc = self.listener_mut(listener_id).expect("listener entry");
                acc.heard_hi = hi.or(acc.heard_hi);
                pair.map(|(older, newer)| AccountingEntry {
                    reason: AccountingReason::Merged,
                    seqs: AccountingSeqs::Pair { older, newer },
                })
            }
            ListenerStep::Skipped { lag, .. } => {
                // Everything consumed after the last heard tick and before the landing tick
                // (or before the oldest held tick when the landing tick is gone too).
                let (end, hi) = match self.tick_at_lag(lag) {
                    Some(t) => (t.hi_before(), t.hi_seq),
                    None => {
                        let end = self.history.front().and_then(HistoryTick::hi_before);
                        (end, end)
                    }
                };
                let acc = self.listener_mut(listener_id).expect("listener entry");
                let first = acc.heard_hi.map_or(0, |h| h + 1);
                acc.heard_hi = hi.or(acc.heard_hi);
                match end {
                    Some(last) if last >= first => Some(AccountingEntry {
                        reason: AccountingReason::Skipped,
                        seqs: AccountingSeqs::Range { first, last },
                    }),
                    _ => None,
                }
            }
        };
        if let (Some(entry), Some(acc)) = (entry, self.listener_mut(listener_id)) {
            push_accounting(&mut acc.log, entry);
        }
    }

    fn listener_mut(&mut self, listener_id: &str) -> Option<&mut ListenerAccounting> {
        if !self.listeners.contains_key(listener_id) {
            self.listeners
                .insert(listener_id.to_string(), ListenerAccounting::default());
        }
        self.listeners.get_mut(listener_id)
    }
}

/// Conference mix graph: one elastic input queue per participant (advanced by a shared
/// 20 ms media clock), per-listener mute masks, optional poses, and exclusive mix groups.
#[derive(Debug)]
pub struct MixGraph {
    inputs: HashMap<ParticipantId, SourceSlot>,
    /// Time of the most recent processed media tick (set by the first push or render).
    clock: Option<Instant>,
    /// Number of media ticks processed so far.
    tick_count: u64,
    /// Per-listener position (tick number) of the next output; trails `tick_count` by at
    /// most `MAX_CATCHUP_TICKS` for a listener whose renders run late.
    listener_ticks: HashMap<ParticipantId, u64>,
    mixing_enabled: bool,
    global_mute: HashSet<ParticipantId>,
    listener_mute: HashMap<(ParticipantId, ParticipantId), bool>,
    /// When an entry exists for a listener, only these participants are mixed (allow-list).
    /// An empty set means the listener hears nobody. Only a listener with no entry at all
    /// (never grouped, never routed, or cleared with [`MixGraph::clear_listener_routes`])
    /// hears every participant. Group operations therefore never delete an entry for a
    /// listener that is or was in a group; they leave it empty.
    listener_routes: HashMap<ParticipantId, HashSet<ParticipantId>>,
    poses: HashMap<ParticipantId, ClientPose>,
    positional_enabled: bool,
    default_mix_placement: MixPlacement,
    tts_mix_placement: MixPlacement,
    /// Per-source named placement (clip inputs, etc.) when no explicit world pose is set.
    source_mix_placements: HashMap<ParticipantId, MixPlacement>,
    tts_poses: HashMap<ParticipantId, ClientPose>,
    distance_params: DistanceParams,
    /// group_id → members
    groups: HashMap<String, HashSet<ParticipantId>>,
    /// participant → group_id
    member_group: HashMap<ParticipantId, String>,
    /// Test accounting on (off by default, see [`Self::set_accounting`]).
    accounting_enabled: bool,
}

impl Default for MixGraph {
    fn default() -> Self {
        Self {
            inputs: HashMap::new(),
            clock: None,
            tick_count: 0,
            listener_ticks: HashMap::new(),
            mixing_enabled: true,
            global_mute: HashSet::new(),
            listener_mute: HashMap::new(),
            listener_routes: HashMap::new(),
            poses: HashMap::new(),
            positional_enabled: false,
            default_mix_placement: MixPlacement::Center,
            tts_mix_placement: MixPlacement::Center,
            source_mix_placements: HashMap::new(),
            tts_poses: HashMap::new(),
            distance_params: DistanceParams::default(),
            groups: HashMap::new(),
            member_group: HashMap::new(),
            accounting_enabled: false,
        }
    }
}

impl MixGraph {
    /// Creates an empty mix graph with mixing enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a participant input slot.
    pub fn add_input(&mut self, participant_id: impl Into<ParticipantId>) {
        let id = participant_id.into();
        let accounting = self.accounting_enabled;
        self.inputs
            .entry(id)
            .or_insert_with(|| SourceSlot::new(accounting));
    }

    /// Turns the test accounting of [`Self::accounting_log`] on or off for every source, also
    /// for sources added later. Off by default: production never writes the rings nor tracks
    /// what each listener heard. Internal, test-only.
    #[doc(hidden)]
    pub fn set_accounting(&mut self, enabled: bool) {
        self.accounting_enabled = enabled;
        for slot in self.inputs.values_mut() {
            slot.queue.set_accounting(enabled);
        }
    }

    /// Removes a participant input slot and related mute / pose / group state.
    pub fn remove_input(&mut self, participant_id: &str) {
        self.inputs.remove(participant_id);
        for slot in self.inputs.values_mut() {
            slot.listeners.remove(participant_id);
        }
        self.listener_ticks.remove(participant_id);
        self.global_mute.remove(participant_id);
        self.poses.remove(participant_id);
        self.source_mix_placements.remove(participant_id);
        self.tts_poses.remove(participant_id);
        self.listener_mute
            .retain(|(listener, target), _| listener != participant_id && target != participant_id);
        // The removed participant's own entry goes with it. Other listeners keep their
        // entry even when it becomes empty: an empty allow-list means "hears nobody", and
        // dropping it would turn an isolated listener into one that hears everyone.
        self.listener_routes.remove(participant_id);
        for sources in self.listener_routes.values_mut() {
            sources.remove(participant_id);
        }

        if let Some(group_id) = self.member_group.remove(participant_id) {
            if let Some(members) = self.groups.get_mut(&group_id) {
                members.remove(participant_id);
            }
            self.rebuild_group_routes(&group_id);
        }
    }

    /// When `false`, every [`Self::render_output`] returns silence (room-wide bypass).
    pub fn set_mixing_enabled(&mut self, enabled: bool) {
        self.mixing_enabled = enabled;
    }

    /// Returns whether room-wide mixing is enabled.
    pub fn mixing_enabled(&self) -> bool {
        self.mixing_enabled
    }

    /// Returns true when `target` is muted for all listeners.
    pub fn is_globally_muted(&self, target: &str) -> bool {
        self.global_mute.contains(target)
    }

    /// Returns true when `target` is muted only for `listener`.
    pub fn is_listener_muted(&self, listener: &str, target: &str) -> bool {
        self.listener_mute
            .get(&(listener.to_string(), target.to_string()))
            .copied()
            .unwrap_or(false)
    }

    /// Mutes `target` for all listeners when `muted` is true.
    pub fn set_global_mute(&mut self, target: impl Into<ParticipantId>, muted: bool) {
        let target = target.into();
        if muted {
            self.global_mute.insert(target);
        } else {
            self.global_mute.remove(&target);
        }
    }

    /// Mutes `target` only for `listener` when `muted` is true.
    pub fn set_listener_mute(
        &mut self,
        listener: impl Into<ParticipantId>,
        target: impl Into<ParticipantId>,
        muted: bool,
    ) {
        let key = (listener.into(), target.into());
        if muted {
            self.listener_mute.insert(key, true);
        } else {
            self.listener_mute.remove(&key);
        }
    }

    /// Restricts `listener` to hear only `sources` (allow-list routing matrix).
    ///
    /// When unset, the listener hears all active participants except self (subject to mutes).
    /// An empty slice is an explicit allow-list with no sources: the listener hears nobody
    /// (fail closed). To go back to hear-everyone, call [`Self::clear_listener_routes`].
    pub fn set_listener_sources(
        &mut self,
        listener: impl Into<ParticipantId>,
        sources: &[ParticipantId],
    ) {
        let listener = listener.into();
        self.listener_routes
            .insert(listener, sources.iter().cloned().collect());
    }

    /// Returns explicit allow-list sources for `listener`, if any.
    pub fn listener_sources(&self, listener: &str) -> Option<&HashSet<ParticipantId>> {
        self.listener_routes.get(listener)
    }

    /// Clears explicit routing for `listener` (revert to hear-all-except-self).
    ///
    /// This is the only way to return to hear-everyone; it also opens a grouped listener to
    /// every participant on the graph, so call it only when that is intended.
    pub fn clear_listener_routes(&mut self, listener: &str) {
        self.listener_routes.remove(listener);
    }

    /// Stores the latest known pose for a participant.
    pub fn set_pose(&mut self, participant_id: impl Into<ParticipantId>, pose: ClientPose) {
        self.poses.insert(participant_id.into(), pose);
    }

    /// Removes a stored pose for a participant.
    pub fn clear_pose(&mut self, participant_id: &str) {
        self.poses.remove(participant_id);
    }

    /// Returns the last known pose for a participant, if any.
    pub fn pose(&self, participant_id: &str) -> Option<ClientPose> {
        self.poses.get(participant_id).copied()
    }

    /// When `true`, [`Self::render_output`] pans sources from last known poses.
    /// When `false`, sources use [`Self::default_mix_placement`].
    pub fn set_positional_enabled(&mut self, enabled: bool) {
        self.positional_enabled = enabled;
    }

    /// Returns whether positional panning is active.
    pub fn positional_enabled(&self) -> bool {
        self.positional_enabled
    }

    /// Default named placement for client sources when positional mixing is off.
    pub fn set_default_mix_placement(&mut self, placement: MixPlacement) {
        self.default_mix_placement = placement;
    }

    /// Returns the default client placement when positional mixing is off.
    pub fn default_mix_placement(&self) -> MixPlacement {
        self.default_mix_placement
    }

    /// Named placement applied to TTS frames via [`Self::pan_tts_frame`].
    pub fn set_tts_mix_placement(&mut self, placement: MixPlacement) {
        self.tts_mix_placement = placement;
    }

    /// Returns the TTS mix placement.
    pub fn tts_mix_placement(&self) -> MixPlacement {
        self.tts_mix_placement
    }

    /// Named placement for a specific source (e.g. clip `play:{id}`) when it has no world pose.
    pub fn set_source_mix_placement(
        &mut self,
        participant_id: impl Into<ParticipantId>,
        placement: MixPlacement,
    ) {
        self.source_mix_placements
            .insert(participant_id.into(), placement);
    }

    /// Clears per-source named placement; default / positional rules apply again.
    pub fn clear_source_mix_placement(&mut self, participant_id: &str) {
        self.source_mix_placements.remove(participant_id);
    }

    /// Returns explicit named placement for `participant_id`, if any.
    pub fn source_mix_placement(&self, participant_id: &str) -> Option<MixPlacement> {
        self.source_mix_placements.get(participant_id).copied()
    }

    /// Sets a world-space TTS speaker pose for `participant_id` (used when positional mixing is on).
    pub fn set_tts_pose(&mut self, participant_id: impl Into<ParticipantId>, pose: ClientPose) {
        self.tts_poses.insert(participant_id.into(), pose);
    }

    /// Clears the live TTS pose for `participant_id`; named [`Self::tts_mix_placement`] applies again.
    pub fn clear_tts_pose(&mut self, participant_id: &str) {
        self.tts_poses.remove(participant_id);
    }

    /// Returns the current TTS speaker pose for `participant_id`, if any.
    pub fn tts_pose(&self, participant_id: &str) -> Option<ClientPose> {
        self.tts_poses.get(participant_id).copied()
    }

    /// Sets distance attenuation parameters for positional panning.
    ///
    /// Defaults: reference distance 1, max distance 50, rolloff 1.
    pub fn set_distance_params(&mut self, params: DistanceParams) {
        self.distance_params = params;
    }

    /// Returns distance attenuation parameters.
    pub fn distance_params(&self) -> DistanceParams {
        self.distance_params
    }

    /// Defines or replaces a mix group's membership and rebuilds listener routes.
    pub fn set_group_members(&mut self, group_id: impl Into<String>, members: &[ParticipantId]) {
        let group_id = group_id.into();
        let member_set: HashSet<ParticipantId> = members.iter().cloned().collect();

        for id in &member_set {
            if let Some(old) = self.member_group.insert(id.clone(), group_id.clone()) {
                if old != group_id {
                    if let Some(old_members) = self.groups.get_mut(&old) {
                        old_members.remove(id);
                    }
                    self.rebuild_group_routes(&old);
                }
            }
        }

        // Members of the previous definition that are not in the new one leave the group and
        // hear nobody (an empty route, never a missing one).
        if let Some(previous) = self.groups.get(&group_id).cloned() {
            for id in previous.difference(&member_set) {
                if self.member_group.get(id) == Some(&group_id) {
                    self.member_group.remove(id);
                    self.listener_routes.insert(id.clone(), HashSet::new());
                }
            }
        }

        self.groups.insert(group_id.clone(), member_set);
        self.rebuild_group_routes(&group_id);
    }

    /// Moves `participant_id` exclusively into `group_id`, updating all affected routes.
    ///
    /// The participant is removed from any previous group. Listener routes for both
    /// the old and new group are rebuilt on the next [`Self::render_output`].
    pub fn move_to_group(
        &mut self,
        participant_id: impl Into<ParticipantId>,
        group_id: impl Into<String>,
    ) {
        let participant_id = participant_id.into();
        let group_id = group_id.into();

        let old_group = self.member_group.remove(&participant_id);
        if let Some(ref old) = old_group {
            if let Some(members) = self.groups.get_mut(old) {
                members.remove(&participant_id);
            }
        }

        self.groups
            .entry(group_id.clone())
            .or_default()
            .insert(participant_id.clone());
        self.member_group.insert(participant_id, group_id.clone());

        if let Some(old) = old_group {
            if old != group_id {
                self.rebuild_group_routes(&old);
            }
        }
        self.rebuild_group_routes(&group_id);
    }

    /// Removes `participant_id` from its mix group (ungrouped: hears nobody).
    pub fn remove_from_group(&mut self, participant_id: &str) {
        let Some(group_id) = self.member_group.remove(participant_id) else {
            return;
        };
        if let Some(members) = self.groups.get_mut(&group_id) {
            members.remove(participant_id);
        }
        // Ungrouped: an empty allow-list, not a missing one (missing means hear everyone).
        self.listener_routes
            .insert(participant_id.to_string(), HashSet::new());
        self.rebuild_group_routes(&group_id);
    }

    fn rebuild_group_routes(&mut self, group_id: &str) {
        let Some(members) = self.groups.get(group_id).cloned() else {
            return;
        };

        for listener in &members {
            let sources: Vec<ParticipantId> =
                members.iter().filter(|m| *m != listener).cloned().collect();
            // A member alone in its group keeps an empty route (hears nobody).
            self.set_listener_sources(listener.clone(), &sources);
        }
        // Participants removed from the group keep the empty route their removal wrote;
        // this never deletes an entry, so no one falls back to hear-everyone.
    }

    /// Queues a PCM frame for a participant (arrival time = now).
    ///
    /// Frames are appended to the source's elastic queue and played one per 20 ms media
    /// tick; bunched arrivals are buffered, not overwritten. See [`crate::elastic`].
    pub fn push_frame(&mut self, participant_id: impl Into<ParticipantId>, frame: Frame) {
        self.push_frame_at(participant_id, frame, Instant::now());
    }

    /// Like [`Self::push_frame`] with an explicit arrival time (tests and simulation).
    pub fn push_frame_at(
        &mut self,
        participant_id: impl Into<ParticipantId>,
        frame: Frame,
        now: Instant,
    ) {
        if self.clock.is_none() {
            self.clock = Some(now);
        }
        let id = participant_id.into();
        let accounting = self.accounting_enabled;
        self.inputs
            .entry(id)
            .or_insert_with(|| SourceSlot::new(accounting))
            .queue
            .push(frame, now);
    }

    /// Records an undecodable inbound packet for `participant_id` (`decode_errors` stat).
    pub fn note_decode_error(&mut self, participant_id: &str, reason: &str, now: Instant) {
        if let Some(slot) = self.inputs.get_mut(participant_id) {
            slot.queue.note_decode_error(reason, now);
        }
    }

    /// Counters and queue depth/target for one source, if registered.
    pub fn source_stats(&self, participant_id: &str) -> Option<SourceStats> {
        self.inputs.get(participant_id).map(|slot| SourceStats {
            listener_catchup_compressed: slot.listener_catchup_compressed,
            listener_skipped: slot.listener_skipped,
            listener_repeated: slot.listener_repeated,
            ..slot.queue.stats()
        })
    }

    /// Pushed frames of `source_id` that `listener_id` did not hear on its own, oldest first
    /// per origin: the queue's merges (slimming, overflow; they apply to every listener) and
    /// this listener's merges and skips. Bounded rings of
    /// [`crate::elastic::ACCOUNTING_LOG_CAPACITY`] entries each.
    ///
    /// Internal test accounting for the continuity tests, not a product API. Empty unless
    /// [`Self::set_accounting`] turned it on.
    #[doc(hidden)]
    pub fn accounting_log(&self, listener_id: &str, source_id: &str) -> Vec<AccountingEntry> {
        let Some(slot) = self.inputs.get(source_id) else {
            return Vec::new();
        };
        let mut out: Vec<AccountingEntry> = slot.queue.accounting_log().copied().collect();
        if let Some(acc) = slot.listeners.get(listener_id) {
            out.extend(acc.log.iter().copied());
        }
        out
    }

    /// Highest push seq of `source_id` at or before the last tick `listener_id` heard of it
    /// (alone, merged or as a skip landing); `None` before its first such render or with the
    /// accounting off. Internal test accounting: the continuity tests wait on it to know the
    /// listener has rendered past a burst's last frame.
    #[doc(hidden)]
    pub fn accounting_heard_hi(&self, listener_id: &str, source_id: &str) -> Option<u64> {
        self.inputs
            .get(source_id)?
            .listeners
            .get(listener_id)?
            .heard_hi
    }

    /// Advances the media clock to `now`: pops one frame per elapsed 20 ms tick from every
    /// source into its current snapshot (catching up when late, capped at
    /// `MAX_CATCHUP_TICKS`).
    ///
    /// A longer gap (an idle period or a stall) resyncs the clock to the newest grid point at
    /// or before `now` and processes exactly one tick: frames queued meanwhile play in order
    /// on the following ticks, and any backlog is slimmed by the queue's shrink rule (counted
    /// as compressed, never skipped). Keeping the 20 ms grid keeps every listener's render
    /// phase: a clock set to `now` would take the phase of whichever listener rendered first,
    /// and another listener's next slot would map onto the tick it just heard.
    pub fn advance_to(&mut self, now: Instant) {
        let Some(clock) = self.clock else {
            self.clock = Some(now);
            return;
        };
        let tick = Duration::from_millis(u64::from(FRAME_MS));
        let ticks = (now.saturating_duration_since(clock).as_micros() / tick.as_micros()) as u64;
        if ticks == 0 {
            return;
        }
        self.clock = Some(clock + tick * ticks as u32);
        let run = if ticks > MAX_CATCHUP_TICKS { 1 } else { ticks };
        for slot in self.inputs.values_mut() {
            for _ in 0..run {
                let popped = slot.queue.pop_with_seqs();
                if slot.history.len() == HISTORY_TICKS {
                    slot.history.pop_front();
                }
                slot.history.push_back(HistoryTick {
                    frame: popped.frame,
                    lo_seq: popped.lo_seq,
                    hi_seq: popped.hi_seq,
                });
            }
        }
        self.tick_count += run;
    }

    /// Pans a TTS frame for `listener_id`.
    ///
    /// When positional mixing is on and a TTS pose is set for `listener_id`, pans against
    /// that listener's pose; otherwise uses [`Self::tts_mix_placement`].
    pub fn pan_tts_frame(&self, frame: &Frame, listener_id: &str) -> Frame {
        if self.positional_enabled {
            if let Some(tts_pose) = self.tts_poses.get(listener_id).copied() {
                let listener_pose = self
                    .poses
                    .get(listener_id)
                    .copied()
                    .unwrap_or_else(ClientPose::center);
                let gains = pan_gains_positional(listener_pose, tts_pose, self.distance_params);
                return apply_pan_gains(frame, gains);
            }
        }
        pan_frame_with_placement(frame, self.tts_mix_placement, self.distance_params)
    }

    fn pan_source_for_listener(&self, listener_id: &str, source_id: &str, frame: &Frame) -> Frame {
        let gains = if self.positional_enabled && self.poses.contains_key(source_id) {
            let listener_pose = self
                .poses
                .get(listener_id)
                .copied()
                .unwrap_or_else(ClientPose::center);
            let source_pose = self
                .poses
                .get(source_id)
                .copied()
                .unwrap_or_else(ClientPose::center);
            pan_gains_positional(listener_pose, source_pose, self.distance_params)
        } else if let Some(placement) = self.source_mix_placements.get(source_id) {
            pan_gains_placement(*placement, self.distance_params)
        } else if self.positional_enabled {
            let listener_pose = self
                .poses
                .get(listener_id)
                .copied()
                .unwrap_or_else(ClientPose::center);
            pan_gains_positional(listener_pose, ClientPose::center(), self.distance_params)
        } else {
            pan_gains_placement(self.default_mix_placement, self.distance_params)
        };
        apply_pan_gains(frame, gains)
    }

    /// Moves `listener_id` to its next output and says which history ticks it hears.
    ///
    /// A listener rendering on time trails the newest tick by exactly one and hears it
    /// ([`ListenerStep::Single`] at lag 0). One whose render ran late trails by more, and
    /// would stay that far behind forever if it stepped one tick per render, because renders
    /// come at the tick rate. So it catches up by one tick per render: the next two ticks
    /// are merged into one output frame ([`ListenerStep::Merged`], the queue's cross-fade,
    /// counted as `listener_catchup_compressed`). Only beyond `MAX_CATCHUP_TICKS` behind does
    /// it jump to the present ([`ListenerStep::Skipped`], counted as `listener_skipped`).
    ///
    /// Listeners render on their own timers, so a render at `now` can lie *before* the
    /// clock (another listener's later slot already advanced it). Such a render is
    /// `behind` whole ticks early: it may only hear ticks up to `tick_count - behind`,
    /// otherwise it would consume a tick whose time has not come and then, finding no new
    /// tick at its next slot, repeat the frame it just played. `behind` is not capped: a
    /// listener whose timer stalled and then fires its missed slots back-to-back renders each
    /// slot at its own tick, one new tick per render. Capping it made such a burst merge ticks
    /// it was not late for and then replay the newest tick until its slots caught up (an
    /// uncounted duplicate per merge). When the history no longer holds the next tick the
    /// listener has not heard, it skips, and every tick it never hears is counted as
    /// `listener_skipped`: a render near the present (its slot's tick at least
    /// `MAX_CATCHUP_TICKS` newer than the oldest held tick) jumps once to `newest`, as a merge
    /// per render could not catch up; a burst render further back hears the oldest held tick
    /// and catches up by merging; a render whose own tick is gone too renders silence.
    ///
    /// A render with no new tick (two renders at the same instant, or a burst slot whose tick
    /// lies before the listener's cursor, `newest <= cursor`) repeats the last heard tick
    /// ([`ListenerStep::Repeated`], counted as `listener_repeated`). A listener's first render
    /// hears the newest tick and is never a repeat.
    fn next_listener_step(&mut self, listener_id: &str, now: Instant) -> ListenerStep {
        let tick = Duration::from_millis(u64::from(FRAME_MS));
        let behind = match self.clock {
            Some(clock) if now < clock => {
                let early = clock.duration_since(now).as_micros();
                u64::try_from(early.div_ceil(tick.as_micros())).unwrap_or(u64::MAX)
            }
            _ => 0,
        };
        let newest = self.tick_count.saturating_sub(behind);
        let tick_count = self.tick_count;
        let first_render = !self.listener_ticks.contains_key(listener_id);
        let cursor = self
            .listener_ticks
            .entry(listener_id.to_string())
            .or_insert(newest);
        let trailing = newest.saturating_sub(*cursor);
        // Oldest tick `frame_at_lag` can still serve (lag < HISTORY_TICKS).
        let oldest_held = tick_count.saturating_sub(HISTORY_TICKS as u64 - 1);
        if trailing > 0 && *cursor + 1 < oldest_held {
            // The next unheard tick is gone; every tick the listener never hears is counted.
            let (heard, skipped) = if newest < oldest_held {
                // This slot's tick is gone too: silence (`frame_at_lag` beyond the history).
                (newest, trailing)
            } else if newest - oldest_held >= MAX_CATCHUP_TICKS {
                // Rendering near the present: one jump, as before (a merge per render cannot
                // catch up).
                (newest, trailing - 1)
            } else {
                (oldest_held, oldest_held - *cursor - 1)
            };
            *cursor = heard;
            return ListenerStep::Skipped {
                lag: tick_count - heard,
                skipped,
            };
        }
        if trailing == 0 && !first_render {
            // No new tick for this render (also `newest < cursor`): repeat the last heard
            // tick, counted.
            return ListenerStep::Repeated {
                lag: tick_count - *cursor,
            };
        }
        if trailing <= 1 {
            // On time: hear the next tick (a first render hears the newest).
            if trailing == 1 {
                *cursor += 1;
            }
            return ListenerStep::Single {
                lag: tick_count - *cursor,
            };
        }
        if trailing > MAX_CATCHUP_TICKS {
            let skipped = trailing - 1;
            *cursor = newest;
            return ListenerStep::Skipped {
                lag: tick_count - newest,
                skipped,
            };
        }
        *cursor += 2;
        ListenerStep::Merged {
            older_lag: tick_count - (*cursor - 1),
            newer_lag: tick_count - *cursor,
        }
    }

    /// Renders the mixed output for `listener_id` at media time `now`.
    ///
    /// Advances the media clock first (see [`Self::advance_to`]), so every listener
    /// rendering in the same 20 ms tick mixes the same per-source frame. Excludes the
    /// listener's own input, applies global and per-listener mute masks, pans each source
    /// (positional or named placement), and returns silence when mixing is disabled.
    pub fn render_output(&mut self, listener_id: &str, now: Instant) -> Frame {
        self.advance_to(now);
        let step = self.next_listener_step(listener_id, now);
        if !self.mixing_enabled {
            return frame::silence_frame();
        }

        let mut sources = Vec::new();
        let mut heard: Vec<ParticipantId> = Vec::new();
        for (participant_id, slot) in &self.inputs {
            if participant_id == listener_id {
                continue;
            }
            if let Some(allowed) = self.listener_routes.get(listener_id) {
                if !allowed.contains(participant_id) {
                    continue;
                }
            }
            if self.global_mute.contains(participant_id) {
                continue;
            }
            if self
                .listener_mute
                .get(&(listener_id.to_string(), participant_id.clone()))
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            let raw = match step {
                ListenerStep::Single { lag }
                | ListenerStep::Repeated { lag }
                | ListenerStep::Skipped { lag, .. } => slot.frame_at_lag(lag),
                ListenerStep::Merged {
                    older_lag,
                    newer_lag,
                } => merge_pair(&slot.frame_at_lag(older_lag), &slot.frame_at_lag(newer_lag)),
            };
            sources.push(self.pan_source_for_listener(listener_id, participant_id, &raw));
            heard.push(participant_id.clone());
        }

        // Listener-level accounting: a frame is never merged, skipped or repeated uncounted.
        // A render with no new tick repeats the last heard tick, counted as
        // `listener_repeated`.
        let (merged, skipped, repeated) = match step {
            ListenerStep::Single { .. } => (0, 0, 0),
            ListenerStep::Repeated { .. } => (0, 0, 1),
            ListenerStep::Merged { .. } => (1, 0, 0),
            ListenerStep::Skipped { skipped, .. } => (0, skipped, 0),
        };
        if self.accounting_enabled {
            for id in &heard {
                if let Some(slot) = self.inputs.get_mut(id) {
                    slot.account(listener_id, step);
                }
            }
        }
        if merged + skipped + repeated > 0 {
            for id in &heard {
                if let Some(slot) = self.inputs.get_mut(id) {
                    slot.listener_catchup_compressed += merged;
                    slot.listener_skipped += skipped;
                    slot.listener_repeated += repeated;
                }
            }
            let n = heard.len() as u64;
            if merged > 0 {
                record_mix_frames(MixFrameOutcome::ListenerCatchupCompressed, merged * n);
            }
            if skipped > 0 {
                record_mix_frames(MixFrameOutcome::ListenerSkipped, skipped * n);
            }
            if repeated > 0 {
                record_mix_frames(MixFrameOutcome::ListenerRepeated, repeated * n);
            }
        }

        MixBus::mix(&sources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spatial::{Quat, Vec3};
    use bytes::Bytes;
    use std::sync::OnceLock;

    /// Shared injected clock origin: sources push at `t0()`.
    fn t0() -> Instant {
        static T0: OnceLock<Instant> = OnceLock::new();
        *T0.get_or_init(Instant::now)
    }

    /// Two media ticks after `t0()`: a lone frame has waited out its prefill and plays.
    fn ready() -> Instant {
        t0() + Duration::from_millis(2 * u64::from(frame::FRAME_MS))
    }

    fn tone_frame(participant: u8, amplitude: i16) -> Frame {
        let mut pcm = vec![0u8; frame::FRAME_BYTES];
        let sample = amplitude.wrapping_mul(i16::from(participant));
        for i in 0..frame::SAMPLES_PER_FRAME {
            pcm[i * 2..i * 2 + 2].copy_from_slice(&sample.to_le_bytes());
        }
        Frame::new(Bytes::from(pcm), None)
    }

    fn mono_stereo(amplitude: i16) -> Frame {
        let mut pcm = vec![0u8; frame::FRAME_BYTES];
        for i in 0..frame::SAMPLES_PER_FRAME / 2 {
            let base = i * 4;
            pcm[base..base + 2].copy_from_slice(&amplitude.to_le_bytes());
            pcm[base + 2..base + 4].copy_from_slice(&amplitude.to_le_bytes());
        }
        Frame::new(Bytes::from(pcm), None)
    }

    fn first_lr(frame: &Frame) -> (i16, i16) {
        (
            i16::from_le_bytes([frame.pcm[0], frame.pcm[1]]),
            i16::from_le_bytes([frame.pcm[2], frame.pcm[3]]),
        )
    }

    #[test]
    fn exclude_self_listener_hears_others_not_self() {
        let mut graph = MixGraph::new();
        graph.add_input("alice");
        graph.add_input("bob");
        graph.add_input("carol");

        graph.push_frame_at("alice", tone_frame(1, 1_000), t0());
        graph.push_frame_at("bob", tone_frame(2, 1_000), t0());
        graph.push_frame_at("carol", tone_frame(3, 1_000), t0());

        let out = graph.render_output("bob", ready());
        let sample = i16::from_le_bytes([out.pcm[0], out.pcm[1]]);
        // alice(1000) + carol(3000), bob excluded
        assert_eq!(sample, 4_000);
    }

    #[test]
    fn global_mute_removes_participant_from_all_outputs() {
        let mut graph = MixGraph::new();
        graph.add_input("alice");
        graph.add_input("bob");
        graph.add_input("carol");
        graph.push_frame_at("alice", tone_frame(1, 5_000), t0());
        graph.push_frame_at("bob", tone_frame(2, 5_000), t0());
        graph.push_frame_at("carol", tone_frame(3, 5_000), t0());

        let before = i16::from_le_bytes([
            graph.render_output("bob", ready()).pcm[0],
            graph.render_output("bob", ready()).pcm[1],
        ]);
        assert_eq!(before, 20_000);

        graph.set_global_mute("alice", true);

        let bob_out = i16::from_le_bytes([
            graph.render_output("bob", ready()).pcm[0],
            graph.render_output("bob", ready()).pcm[1],
        ]);
        let carol_out = i16::from_le_bytes([
            graph.render_output("carol", ready()).pcm[0],
            graph.render_output("carol", ready()).pcm[1],
        ]);

        assert_eq!(bob_out, 15_000);
        assert_eq!(carol_out, 10_000);
    }

    #[test]
    fn listener_mute_only_affects_that_output() {
        let mut graph = MixGraph::new();
        graph.add_input("alice");
        graph.add_input("bob");
        graph.add_input("carol");
        graph.push_frame_at("alice", tone_frame(1, 2_000), t0());
        graph.push_frame_at("bob", tone_frame(2, 2_000), t0());
        graph.push_frame_at("carol", tone_frame(3, 2_000), t0());

        graph.set_listener_mute("bob", "alice", true);

        let bob_out = graph.render_output("bob", ready());
        let carol_out = graph.render_output("carol", ready());

        let bob_sample = i16::from_le_bytes([bob_out.pcm[0], bob_out.pcm[1]]);
        let carol_sample = i16::from_le_bytes([carol_out.pcm[0], carol_out.pcm[1]]);

        assert_eq!(bob_sample, 6_000);
        assert_eq!(carol_sample, 6_000);
    }

    #[test]
    fn mixing_disabled_returns_silence_on_all_outputs() {
        let mut graph = MixGraph::new();
        graph.add_input("alice");
        graph.add_input("bob");
        graph.push_frame_at("alice", tone_frame(1, 10_000), t0());
        graph.push_frame_at("bob", tone_frame(2, 10_000), t0());

        graph.set_mixing_enabled(false);

        assert_eq!(
            graph.render_output("alice", ready()),
            frame::silence_frame()
        );
        assert_eq!(graph.render_output("bob", ready()), frame::silence_frame());
    }

    #[test]
    fn listener_route_allow_list_limits_mix_sources() {
        let mut graph = MixGraph::new();
        graph.add_input("alice");
        graph.add_input("bob");
        graph.add_input("carol");
        graph.push_frame_at("alice", tone_frame(1, 1_000), t0());
        graph.push_frame_at("bob", tone_frame(2, 1_000), t0());
        graph.push_frame_at("carol", tone_frame(3, 1_000), t0());

        graph.set_listener_sources("bob", &["alice".to_string()]);

        let bob_sample = i16::from_le_bytes([
            graph.render_output("bob", ready()).pcm[0],
            graph.render_output("bob", ready()).pcm[1],
        ]);
        assert_eq!(bob_sample, 1_000);

        graph.clear_listener_routes("bob");
        let bob_all = i16::from_le_bytes([
            graph.render_output("bob", ready()).pcm[0],
            graph.render_output("bob", ready()).pcm[1],
        ]);
        assert_eq!(bob_all, 4_000);
    }

    fn lone_tone(graph: &mut MixGraph, id: &str, amp: i16) {
        graph.add_input(id);
        graph.push_frame_at(id, tone_frame(1, amp), t0());
    }

    fn sample_of(graph: &mut MixGraph, listener: &str) -> i16 {
        let f = graph.render_output(listener, ready());
        i16::from_le_bytes([f.pcm[0], f.pcm[1]])
    }

    fn two_groups() -> MixGraph {
        let mut graph = MixGraph::new();
        for (id, amp) in [("A", 1_000), ("B", 2_000), ("C", 3_000), ("D", 4_000)] {
            lone_tone(&mut graph, id, amp);
        }
        graph.set_group_members("red", &["A".into(), "B".into()]);
        graph.set_group_members("blue", &["C".into(), "D".into()]);
        graph
    }

    #[test]
    fn remove_input_keeps_empty_route_so_last_listener_hears_nobody() {
        let mut graph = two_groups();
        assert_eq!(sample_of(&mut graph, "A"), 2_000);
        graph.remove_input("B");
        assert_eq!(graph.listener_sources("A"), Some(&HashSet::new()));
        assert_eq!(sample_of(&mut graph, "A"), 0);
        assert!(graph.listener_sources("B").is_none());
    }

    #[test]
    fn remove_from_group_leaves_leaver_and_lone_member_hearing_nobody() {
        let mut graph = two_groups();
        graph.remove_from_group("C");
        assert_eq!(graph.listener_sources("C"), Some(&HashSet::new()));
        assert_eq!(sample_of(&mut graph, "C"), 0);
        assert_eq!(sample_of(&mut graph, "D"), 0);
        // The other group is untouched.
        assert_eq!(sample_of(&mut graph, "A"), 2_000);
    }

    #[test]
    fn set_group_members_reassignment_drops_removed_member_to_silence() {
        let mut graph = two_groups();
        graph.set_group_members("red", &["A".into()]);
        assert_eq!(sample_of(&mut graph, "B"), 0);
        assert_eq!(sample_of(&mut graph, "A"), 0);
        assert_eq!(graph.listener_sources("B"), Some(&HashSet::new()));
    }

    #[test]
    fn never_grouped_listener_hears_everyone_and_clear_routes_reopens() {
        let mut graph = MixGraph::new();
        for (id, amp) in [("A", 1_000), ("B", 2_000), ("C", 3_000)] {
            lone_tone(&mut graph, id, amp);
        }
        assert_eq!(sample_of(&mut graph, "A"), 5_000);
        graph.set_listener_sources("A", &[]);
        assert_eq!(sample_of(&mut graph, "A"), 0);
        graph.clear_listener_routes("A");
        assert!(graph.listener_sources("A").is_none());
        assert_eq!(sample_of(&mut graph, "A"), 5_000);
    }

    #[test]
    fn groups_isolate_abc_from_df() {
        let mut graph = MixGraph::new();
        for id in ["A", "B", "C", "D", "F"] {
            graph.add_input(id);
            graph.push_frame_at(id, mono_stereo(5_000), t0());
        }

        graph.set_group_members("g1", &["A".into(), "B".into(), "C".into()]);
        graph.set_group_members("g2", &["D".into(), "F".into()]);

        let a_out = graph.render_output("A", ready());
        let d_out = graph.render_output("D", ready());
        let (a_l, _) = first_lr(&a_out);
        let (d_l, _) = first_lr(&d_out);

        // A hears B + C (two sources), D hears F only (one source)
        assert!(a_l > d_l);
        assert!(d_l > 0);
    }

    #[test]
    fn move_to_group_mid_graph_updates_routes() {
        let mut graph = MixGraph::new();
        for id in ["A", "B", "C", "D", "F"] {
            graph.add_input(id);
            graph.push_frame_at(id, mono_stereo(8_000), t0());
        }

        graph.set_group_members("g1", &["A".into(), "B".into(), "C".into()]);
        graph.set_group_members("g2", &["D".into(), "F".into()]);

        // A hears B and C before move
        let before = graph.render_output("A", ready());
        let (before_l, _) = first_lr(&before);
        assert!(before_l > 0);

        graph.move_to_group("A", "g2");

        // A no longer hears B (not in g2 allow-list)
        graph.push_frame_at("B", mono_stereo(20_000), t0());
        let a_after = graph.render_output("A", ready());
        let (a_l, _) = first_lr(&a_after);
        // A hears D and F only
        assert!(a_l > 0);

        // D now hears A
        let d_out = graph.render_output("D", ready());
        let (d_l, _) = first_lr(&d_out);
        assert!(d_l > 0);

        // B no longer hears A — only C remains in g1 for B
        let b_out = graph.render_output("B", ready());
        let (b_l, _) = first_lr(&b_out);
        assert!(b_l > 0);
        assert!(b_l < before_l);
    }

    #[test]
    fn positional_on_source_right_is_louder_in_right() {
        let mut graph = MixGraph::new();
        graph.add_input("listener");
        graph.add_input("source");
        graph.set_positional_enabled(true);

        graph.set_pose(
            "listener",
            ClientPose {
                position: Vec3::ZERO,
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_pose(
            "source",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );

        graph.push_frame_at("source", mono_stereo(10_000), t0());
        graph.set_listener_sources("listener", &["source".to_string()]);

        let out = graph.render_output("listener", ready());
        let (l, r) = first_lr(&out);
        assert!(r > l);
    }

    #[test]
    fn positional_off_uses_named_placement_not_last_pose() {
        let mut graph = MixGraph::new();
        graph.add_input("listener");
        graph.add_input("source");

        graph.set_pose(
            "source",
            ClientPose {
                position: Vec3::try_new(5.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );

        graph.set_positional_enabled(true);
        graph.push_frame_at("source", mono_stereo(10_000), t0());
        graph.set_listener_sources("listener", &["source".to_string()]);
        let on = graph.render_output("listener", ready());
        let (_, r_on) = first_lr(&on);

        graph.set_positional_enabled(false);
        graph.set_default_mix_placement(MixPlacement::Left);
        let off_left = graph.render_output("listener", ready());
        let (l_off, r_off) = first_lr(&off_left);
        assert!(l_off > r_off);

        graph.set_positional_enabled(true);
        let on_again = graph.render_output("listener", ready());
        let (l_again, r_again) = first_lr(&on_again);
        assert!(r_again > l_again);
        assert!((r_again - r_on).abs() < 500);
    }

    #[test]
    fn source_mix_placement_left_pans_when_positional_off() {
        let mut graph = MixGraph::new();
        graph.add_input("listener");
        graph.add_input("source");
        graph.set_source_mix_placement("source", MixPlacement::Left);
        graph.push_frame_at("source", mono_stereo(10_000), t0());
        graph.set_listener_sources("listener", &["source".to_string()]);
        let out = graph.render_output("listener", ready());
        let (l, r) = first_lr(&out);
        assert!(l > r);
    }

    #[test]
    fn tts_mix_placement_right_pans_frame() {
        let graph = MixGraph {
            tts_mix_placement: MixPlacement::Right,
            ..MixGraph::new()
        };
        let frame = mono_stereo(10_000);
        let panned = graph.pan_tts_frame(&frame, "listener");
        let (l, r) = first_lr(&panned);
        assert!(r > l);
    }

    #[test]
    fn tts_pose_right_pans_frame_when_positional_on() {
        let mut graph = MixGraph::new();
        graph.set_positional_enabled(true);
        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let frame = mono_stereo(10_000);
        let panned = graph.pan_tts_frame(&frame, "listener");
        let (l, r) = first_lr(&panned);
        assert!(r > l);
    }

    fn left_only_stereo(amplitude: i16) -> Frame {
        let mut pcm = vec![0u8; frame::FRAME_BYTES];
        for i in 0..frame::SAMPLES_PER_FRAME / 2 {
            let base = i * 4;
            pcm[base..base + 2].copy_from_slice(&amplitude.to_le_bytes());
        }
        Frame::new(Bytes::from(pcm), None)
    }

    #[test]
    fn tts_pose_right_pans_left_only_frame() {
        let mut graph = MixGraph::new();
        graph.set_positional_enabled(true);
        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let frame = left_only_stereo(10_000);
        let panned = graph.pan_tts_frame(&frame, "listener");
        let (l, r) = first_lr(&panned);
        assert!(r > l * 3 / 2);
        assert!(r > 0);
    }

    #[test]
    fn tts_pose_ignored_when_positional_off() {
        let mut graph = MixGraph::new();
        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_tts_mix_placement(MixPlacement::Center);
        let frame = mono_stereo(10_000);
        let panned = graph.pan_tts_frame(&frame, "listener");
        let (l, r) = first_lr(&panned);
        assert!((l - r).abs() < 500);
    }

    #[test]
    fn tts_pose_clear_falls_back_to_named_placement() {
        let mut graph = MixGraph::new();
        graph.set_positional_enabled(true);
        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_tts_mix_placement(MixPlacement::Right);
        graph.clear_tts_pose("listener");
        let frame = mono_stereo(10_000);
        let panned = graph.pan_tts_frame(&frame, "listener");
        let (l, r) = first_lr(&panned);
        assert!(r > l);
    }

    #[test]
    fn expired_leftover_mic_does_not_mask_tts_pan_right() {
        let mut graph = MixGraph::new();
        graph.add_input("listener");
        graph.add_input("talker");
        graph.set_positional_enabled(true);
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_source_mix_placement("talker", MixPlacement::Left);
        graph.push_frame_at("talker", mono_stereo(10_000), t0());

        let (l_now, r_now) = first_lr(&graph.render_output("listener", ready()));
        assert!(l_now > r_now);

        // Four ticks later the lone frame is long gone: one faded concealment, then silence.
        let mut last = frame::silence_frame();
        for k in 1..=4u64 {
            let at = ready() + Duration::from_millis(k * u64::from(frame::FRAME_MS));
            last = graph.render_output("listener", at);
        }
        let (l_after, r_after) = first_lr(&last);
        assert_eq!(l_after, 0);
        assert_eq!(r_after, 0);

        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let panned = graph.pan_tts_frame(&mono_stereo(10_000), "listener");
        let (tl, tr) = first_lr(&panned);
        assert!(tr > tl * 3 / 2);
    }

    #[test]
    fn frame_buffer_two_listeners_hear_same_frame_within_hold() {
        let mut graph = MixGraph::new();
        graph.add_input("listener_a");
        graph.add_input("listener_b");
        graph.add_input("talker");
        graph.set_listener_sources("listener_a", &["talker".to_string()]);
        graph.set_listener_sources("listener_b", &["talker".to_string()]);
        graph.push_frame_at("talker", mono_stereo(8_000), t0());

        let a1 = graph.render_output("listener_a", ready());
        let b1 = graph.render_output("listener_b", ready());
        assert_eq!(a1, b1);

        let (mut a2, mut b2) = (frame::silence_frame(), frame::silence_frame());
        for k in 1..=4u64 {
            let at = ready() + Duration::from_millis(k * u64::from(frame::FRAME_MS));
            a2 = graph.render_output("listener_a", at);
            b2 = graph.render_output("listener_b", at);
        }
        assert_eq!(a2, frame::silence_frame());
        assert_eq!(b2, frame::silence_frame());
    }

    #[test]
    fn tts_pose_flip_repans_dual_mono_left_after_right() {
        let mut graph = MixGraph::new();
        graph.set_positional_enabled(true);
        let frame = mono_stereo(12_000);
        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let (l_right, r_right) = first_lr(&graph.pan_tts_frame(&frame, "listener"));
        assert!(r_right > l_right * 3 / 2);

        graph.set_tts_pose(
            "listener",
            ClientPose {
                position: Vec3::try_new(-3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let (l_left, r_left) = first_lr(&graph.pan_tts_frame(&frame, "listener"));
        assert!(l_left > r_left * 3 / 2);
    }

    #[test]
    fn tts_pose_per_listener_independent() {
        let mut graph = MixGraph::new();
        graph.set_positional_enabled(true);
        graph.set_tts_pose(
            "a",
            ClientPose {
                position: Vec3::try_new(3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_tts_pose(
            "b",
            ClientPose {
                position: Vec3::try_new(-3.0, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        let frame = mono_stereo(10_000);
        let (a_l, a_r) = first_lr(&graph.pan_tts_frame(&frame, "a"));
        let (b_l, b_r) = first_lr(&graph.pan_tts_frame(&frame, "b"));
        assert!(a_r > a_l);
        assert!(b_l > b_r);
    }

    fn sine_stereo_frame(freq_hz: f32, amplitude: i16, phase: &mut f64) -> Frame {
        let sample_rate = f64::from(frame::SAMPLE_RATE);
        let mut pcm = vec![0u8; frame::FRAME_BYTES];
        for i in 0..frame::SAMPLES_PER_CHANNEL {
            let t = *phase / sample_rate;
            let sample = (f64::from(amplitude)
                * (2.0 * std::f64::consts::PI * f64::from(freq_hz) * t).sin())
                as i16;
            *phase += 1.0;
            let base = i * 4;
            pcm[base..base + 2].copy_from_slice(&sample.to_le_bytes());
            pcm[base + 2..base + 4].copy_from_slice(&sample.to_le_bytes());
        }
        Frame::new(Bytes::from(pcm), None)
    }

    fn extract_channel_i16(pcm: &[u8], channel: usize) -> Vec<i16> {
        let mut out = Vec::with_capacity(frame::SAMPLES_PER_CHANNEL);
        let mut i = channel * 2;
        while i + 1 < pcm.len() {
            out.push(i16::from_le_bytes([pcm[i], pcm[i + 1]]));
            i += 4;
        }
        out
    }

    fn goertzel_power(samples: &[i16], sample_rate: u32, target_freq: f32) -> f64 {
        let n = samples.len();
        if n == 0 {
            return 0.0;
        }
        let k =
            (0.5 + (n as f64) * f64::from(target_freq) / f64::from(sample_rate)).floor() as usize;
        let omega = (2.0 * std::f64::consts::PI * k as f64) / n as f64;
        let coeff = 2.0 * omega.cos();
        let mut s1 = 0.0f64;
        let mut s2 = 0.0f64;
        for &sample in samples {
            let x = f64::from(sample);
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        s1 * s1 + s2 * s2 - coeff * s1 * s2
    }

    fn setup_three_client_positional_graph(c1_x: f32, c3_x: f32) -> MixGraph {
        let mut graph = MixGraph::new();
        for id in ["c1", "c2", "c3"] {
            graph.add_input(id);
        }
        graph.set_positional_enabled(true);
        graph.set_pose(
            "c2",
            ClientPose {
                position: Vec3::ZERO,
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_pose(
            "c1",
            ClientPose {
                position: Vec3::try_new(c1_x, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_pose(
            "c3",
            ClientPose {
                position: Vec3::try_new(c3_x, 0.0, 0.0).unwrap(),
                orientation: Quat::IDENTITY,
            },
        );
        graph.set_listener_sources("c2", &["c1".to_string(), "c3".to_string()]);
        graph
    }

    fn render_listener_accumulated(
        graph: &mut MixGraph,
        frame_count: usize,
    ) -> (Vec<i16>, Vec<i16>) {
        let mut phase_c1 = 0.0;
        let mut phase_c3 = 0.0;
        let mut left = Vec::with_capacity(frame_count * frame::SAMPLES_PER_CHANNEL);
        let mut right = Vec::with_capacity(frame_count * frame::SAMPLES_PER_CHANNEL);
        for i in 0..frame_count {
            let now = t0() + Duration::from_millis(i as u64 * u64::from(frame::FRAME_MS));
            graph.push_frame_at("c1", sine_stereo_frame(440.0, 10_000, &mut phase_c1), now);
            graph.push_frame_at("c3", sine_stereo_frame(880.0, 10_000, &mut phase_c3), now);
            let out = graph.render_output("c2", now);
            left.extend(extract_channel_i16(&out.pcm, 0));
            right.extend(extract_channel_i16(&out.pcm, 1));
        }
        (left, right)
    }

    fn assert_two_sine_pan_sides(left: &[i16], right: &[i16], expect_440_on_right: bool) {
        let sample_rate = frame::SAMPLE_RATE;
        let p440_l = goertzel_power(left, sample_rate, 440.0);
        let p440_r = goertzel_power(right, sample_rate, 440.0);
        let p880_l = goertzel_power(left, sample_rate, 880.0);
        let p880_r = goertzel_power(right, sample_rate, 880.0);

        let min_ratio = 2.0;
        if expect_440_on_right {
            assert!(
                p440_r >= min_ratio * p440_l,
                "440 Hz should dominate right (L={p440_l}, R={p440_r})"
            );
            assert!(
                p440_r >= min_ratio * p880_r,
                "440 Hz on right should beat 880 Hz on right (440R={p440_r}, 880R={p880_r})"
            );
            assert!(
                p880_l >= min_ratio * p880_r,
                "880 Hz should dominate left (L={p880_l}, R={p880_r})"
            );
            assert!(
                p880_l >= min_ratio * p440_l,
                "880 Hz on left should beat 440 Hz on left (880L={p880_l}, 440L={p440_l})"
            );
        } else {
            assert!(
                p440_l >= min_ratio * p440_r,
                "440 Hz should dominate left after pose swap (L={p440_l}, R={p440_r})"
            );
            assert!(
                p440_l >= min_ratio * p880_l,
                "440 Hz on left should beat 880 Hz on left (440L={p440_l}, 880L={p880_l})"
            );
            assert!(
                p880_r >= min_ratio * p880_l,
                "880 Hz should dominate right after pose swap (L={p880_l}, R={p880_r})"
            );
            assert!(
                p880_r >= min_ratio * p440_r,
                "880 Hz on right should beat 440 Hz on right (880R={p880_r}, 440R={p440_r})"
            );
        }
    }

    #[test]
    fn positional_two_sine_sources_pan_to_correct_stereo_sides() {
        let mut graph = setup_three_client_positional_graph(3.0, -3.0);
        let (left, right) = render_listener_accumulated(&mut graph, 15);
        assert_two_sine_pan_sides(&left, &right, true);

        let mut swapped = setup_three_client_positional_graph(-3.0, 3.0);
        let (left_swapped, right_swapped) = render_listener_accumulated(&mut swapped, 15);
        assert_two_sine_pan_sides(&left_swapped, &right_swapped, false);
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn first_sample(f: &Frame) -> i16 {
        i16::from_le_bytes([f.pcm[0], f.pcm[1]])
    }

    #[test]
    fn bunched_push_reaches_listener_in_order_one_per_tick() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        // 10 frames in one instant: values 1000..=1900 (constant per frame, centre pan).
        for i in 0..10 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t0());
        }
        let mut heard = Vec::new();
        for k in 1..=10u64 {
            let out = graph.render_output("listener", t0() + ms(20 * k));
            heard.push(first_sample(&out));
        }
        let expected: Vec<i16> = (0..10)
            .map(|i| first_sample(&graph_pan(1_000 + 100 * i)))
            .collect();
        assert_eq!(heard, expected);
        let s = graph.source_stats("talker").unwrap();
        assert_eq!((s.pushed, s.played, s.compressed, s.depth), (10, 10, 0, 0));
    }

    /// First sample after the graph's default (centre) pan of a constant frame.
    fn graph_pan(amplitude: i16) -> Frame {
        let graph = MixGraph::new();
        graph.pan_source_for_listener("listener", "talker", &tone_frame(1, amplitude))
    }

    #[test]
    fn three_listeners_in_one_tick_hear_the_same_frame() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        for l in ["a", "b", "c"] {
            graph.set_listener_sources(l, &["talker".to_string()]);
        }
        for i in 0..6 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t0());
        }
        for k in 1..=4u64 {
            let now = t0() + ms(20 * k);
            let a = graph.render_output("a", now);
            let b = graph.render_output("b", now + ms(3));
            let c = graph.render_output("c", now + ms(9));
            assert_eq!(a, b);
            assert_eq!(b, c);
        }
        // Rendering three listeners per tick did not triple the consumption.
        assert_eq!(graph.source_stats("talker").unwrap().played, 4);
    }

    #[test]
    fn late_render_catches_up_one_tick_per_elapsed_20ms() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        for i in 0..8 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t0());
        }
        graph.render_output("listener", t0() + ms(20));
        assert_eq!(graph.source_stats("talker").unwrap().played, 1);
        // 100 ms late: five ticks elapsed since the last tick.
        graph.render_output("listener", t0() + ms(120));
        assert_eq!(graph.source_stats("talker").unwrap().played, 6);
    }

    #[test]
    fn late_listener_catches_up_by_merging_never_by_skipping() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        for i in 0..8 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t0());
        }
        let mut heard = Vec::new();
        // First render on time, then the listener's timer stalls for 80 ms and fires twice
        // back-to-back (the way a delayed JS timer does), then runs on time again.
        for ms_after in [20u64, 100, 100, 120, 140] {
            let out = graph.render_output("listener", t0() + ms(ms_after));
            heard.push(first_sample(&out));
        }
        let amp = |i: i16| first_sample(&graph_pan(1_000 + 100 * i));
        // Frames 1+2 and 3+4 each come out as one merged frame (it starts with the older
        // frame); the listener is back on the live tick afterwards.
        assert_eq!(heard, vec![amp(0), amp(1), amp(3), amp(5), amp(6)]);
        let s = graph.source_stats("talker").unwrap();
        assert_eq!(s.listener_catchup_compressed, 2);
        assert_eq!(s.listener_skipped, 0);
    }

    /// Distinct, loud-enough (above the merge silence threshold) amplitude per frame index.
    fn marker_amp(k: u64) -> i16 {
        1_000 + 10 * k as i16
    }

    /// Frame indices a rendered output carries: a merged frame starts with the older frame and
    /// ends with the newer one, a single frame carries one.
    fn indices_in(out: &Frame, table: &HashMap<i16, u64>) -> Vec<u64> {
        let first = first_sample(out);
        let last = i16::from_le_bytes([out.pcm[out.pcm.len() - 2], out.pcm[out.pcm.len() - 1]]);
        let mut v: Vec<u64> = [first, last]
            .iter()
            .filter_map(|s| table.get(s).copied())
            .collect();
        v.dedup();
        v
    }

    /// Renders a paced source (frame k arrives at 20 k ms) at 20 ms slots in which the given
    /// slots are never rendered (as a JS pump that drops due slots does). Returns the indices
    /// each render carried and the final source stats.
    fn run_with_skipped_slots(
        total: u64,
        skipped_after: impl Fn(u64) -> u64,
    ) -> (Vec<Vec<u64>>, SourceStats, u64) {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..total)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut carried = Vec::new();
        let (mut slot, mut pushed) = (0u64, 0u64);
        while slot < total + 5 {
            slot += 1;
            slot += skipped_after(slot);
            while pushed < total && pushed <= slot {
                graph.push_frame_at(
                    "talker",
                    tone_frame(1, marker_amp(pushed)),
                    t0() + ms(20 * pushed),
                );
                pushed += 1;
            }
            let out = graph.render_output("listener", t0() + ms(20 * slot + 3));
            carried.push(indices_in(&out, &table));
        }
        let stats = graph.source_stats("talker").unwrap();
        let silent_ticks = graph.tick_count - stats.played;
        (carried, stats, silent_ticks)
    }

    /// A paced source (frame k pushed at 20 k ms) heard by a `driver` that renders on time
    /// (slot phase +3 ms, so it advances the media clock) and a `listener` (phase +7 ms) whose
    /// timer stalls from wall time `stall_at` for `stall_ms` and then fires every missed slot
    /// back-to-back with its *scheduled* time (tokio `MissedTickBehavior::Burst`, as the
    /// conference outbound loop renders). Returns the indices each listener render carried
    /// and the final source stats.
    fn run_listener_burst_after_stall(
        total: u64,
        stall_at: u64,
        stall_ms: u64,
    ) -> (Vec<Vec<u64>>, SourceStats) {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..total)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut carried = Vec::new();
        let mut next_listener_slot = 1u64;
        for wall in 0..(20 * (total + 5)) {
            if wall % 20 == 0 && wall / 20 < total {
                let k = wall / 20;
                graph.push_frame_at("talker", tone_frame(1, marker_amp(k)), t0() + ms(20 * k));
            }
            if wall % 20 == 3 {
                graph.render_output("driver", t0() + ms(wall));
            }
            let stalled = wall >= stall_at && wall < stall_at + stall_ms;
            while !stalled && 20 * next_listener_slot + 7 <= wall {
                let out = graph.render_output("listener", t0() + ms(20 * next_listener_slot + 7));
                carried.push(indices_in(&out, &table));
                next_listener_slot += 1;
            }
        }
        (carried, graph.source_stats("talker").unwrap())
    }

    #[test]
    fn listener_returning_after_a_history_overrun_jumps_once() {
        // Paced talker; `driver` renders every slot at +3 ms; `listener` renders slots 1..=10
        // at +7 ms, none for 11..=39 (its pump dropped them), then 40..=60. Its cursor is then
        // older than the history while it renders near the present: it must jump once.
        let total = 62u64;
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..total)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut carried: Vec<(u64, Vec<u64>)> = Vec::new();
        for slot in 0..=60u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            graph.render_output("driver", t0() + ms(20 * slot + 3));
            if (1..=10).contains(&slot) || (40..=60).contains(&slot) {
                let out = graph.render_output("listener", t0() + ms(20 * slot + 7));
                carried.push((slot, indices_in(&out, &table)));
            }
        }
        let after: Vec<u64> = carried
            .iter()
            .filter(|(slot, _)| *slot >= 40)
            .flat_map(|(_, v)| v.iter().copied())
            .collect();
        assert!(
            after.windows(2).all(|w| w[1] == w[0] + 1),
            "a second jump after returning: {carried:?}"
        );
        let last_before = *carried
            .iter()
            .filter(|(slot, _)| *slot <= 10)
            .flat_map(|(_, v)| v.iter())
            .max()
            .unwrap();
        let unheard = after[0] - last_before - 1;
        let stats = graph.source_stats("talker").unwrap();
        assert_eq!(unheard, stats.listener_skipped, "{stats:?} {carried:?}");
        assert_eq!(stats.listener_catchup_compressed, 0, "{stats:?}");
    }

    #[test]
    fn listener_returning_early_within_the_history_hears_the_oldest_held_tick_then_catches_up() {
        // Paced talker; `driver` renders every slot 0..=60 at +3 ms; `listener` renders slots
        // 1..=10 at +7 ms, then, after slot 60, slots 46..=60 back to back at their scheduled
        // times (20 s + 7). At its first return render (slot 46) the newest tick is about 46
        // while the history holds ticks from about 60 - (HISTORY_TICKS - 1) = 43: newest -
        // oldest_held = 3 < MAX_CATCHUP_TICKS and the cursor (10) is older than oldest_held, so
        // it hears the oldest held tick (not the newest) and catches up by merging.
        let total = 62u64;
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..total)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut driver_heard: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut before: Vec<u64> = Vec::new();
        for slot in 0..=60u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            let out = graph.render_output("driver", t0() + ms(20 * slot + 3));
            driver_heard.insert(slot, indices_in(&out, &table));
            if (1..=10).contains(&slot) {
                let out = graph.render_output("listener", t0() + ms(20 * slot + 7));
                before.extend(indices_in(&out, &table));
            }
        }
        let mut carried: Vec<Vec<u64>> = Vec::new();
        for slot in 46..=60u64 {
            let out = graph.render_output("listener", t0() + ms(20 * slot + 7));
            carried.push(indices_in(&out, &table));
        }
        let after: Vec<u64> = carried.iter().flatten().copied().collect();
        let mut heard = before.clone();
        heard.extend(after.iter().copied());
        assert!(
            heard.windows(2).all(|w| w[0] < w[1]),
            "a frame was heard twice or out of order: {before:?} {carried:?}"
        );
        let newest_at_return = *driver_heard[&46].iter().max().unwrap();
        let newest_now = *driver_heard[&60].iter().max().unwrap();
        let oldest_held = newest_now - (HISTORY_TICKS as u64 - 1);
        assert_eq!(after[0], oldest_held, "{carried:?}");
        assert!(after[0] < newest_at_return, "{carried:?}");
        let last_before = *before.iter().max().unwrap();
        let stats = graph.source_stats("talker").unwrap();
        let unheard = (last_before..=newest_now)
            .filter(|k| !heard.contains(k))
            .count() as u64;
        assert_eq!(unheard, stats.listener_skipped, "{stats:?} {carried:?}");
        assert!(
            stats.listener_skipped < newest_at_return - last_before - 1,
            "took the jump arm: {stats:?} {carried:?}"
        );
        assert!(stats.listener_catchup_compressed > 0, "{stats:?}");
    }

    /// Like `run_listener_burst_after_stall`, but the listener is paced by `OutboundPacer`
    /// (the conference outbound loop): after the stall it renders at most `MAX_BURST_WRITES`
    /// slots per wall tick. Returns `(wall ms, indices heard)` per render.
    fn run_listener_paced_after_stall(
        total: u64,
        stall_at: u64,
        stall_ms: u64,
    ) -> (
        Vec<(u64, Vec<u64>)>,
        SourceStats,
        crate::pacer::OutboundPacer,
    ) {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..total)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut pacer = crate::pacer::OutboundPacer::new(t0() + ms(7));
        let mut carried = Vec::new();
        for wall in 0..(20 * (total + 5)) {
            if wall % 20 == 0 && wall / 20 < total {
                let k = wall / 20;
                graph.push_frame_at("talker", tone_frame(1, marker_amp(k)), t0() + ms(20 * k));
            }
            if wall % 20 == 3 {
                graph.render_output("driver", t0() + ms(wall));
            }
            let stalled = wall >= stall_at && wall < stall_at + stall_ms;
            if !stalled && t0() + ms(wall) >= pacer.next_due() {
                for at in pacer.due_slots(t0() + ms(wall)).at {
                    let out = graph.render_output("listener", at);
                    carried.push((wall, indices_in(&out, &table)));
                }
            }
        }
        (carried, graph.source_stats("talker").unwrap(), pacer)
    }

    #[test]
    fn listener_paced_after_a_one_second_stall_writes_at_most_four_back_to_back() {
        let (carried, stats, pacer) = run_listener_paced_after_stall(120, 400, 1000);
        let mut per_wall: HashMap<u64, usize> = HashMap::new();
        for (wall, _) in &carried {
            *per_wall.entry(*wall).or_default() += 1;
        }
        let max_burst = per_wall.values().copied().max().unwrap_or(0) as u64;
        assert!(
            max_burst <= 4, // literal: independent of the constant under test
            "{max_burst} back-to-back writes: {carried:?}"
        );
        let mut flat: Vec<u64> = carried
            .iter()
            .flat_map(|(_, v)| v.iter().copied())
            .collect();
        // Up to the last frame; after it the queue conceals (a counted repeat).
        let end = flat
            .iter()
            .position(|&k| k == 119)
            .expect("last frame heard");
        flat.truncate(end + 1);
        assert!(
            flat.windows(2).all(|w| w[0] < w[1]),
            "a frame was heard twice or out of order: {carried:?}"
        );
        let span = flat.iter().max().unwrap() - flat.iter().min().unwrap() + 1;
        assert_eq!(
            flat.len() as u64 + stats.listener_skipped,
            span,
            "{stats:?} {carried:?}"
        );
        assert!(stats.listener_skipped > 0, "stall must overrun: {stats:?}");
        assert_eq!(
            carried.len() as u64 + pacer.skipped_total(),
            pacer.written()
        );
    }

    #[test]
    fn listener_burst_after_a_stall_never_replays_a_heard_frame() {
        // Up to 340 ms the history still holds every missed tick: each burst render hears
        // the next tick on its own, nothing is merged, skipped or repeated. Before the fix a
        // 240 ms stall merged two pairs of ticks and then replayed the newest tick twice.
        for stall_ms in [60u64, 100, 160, 240, 400, 600] {
            let (carried, stats) = run_listener_burst_after_stall(80, 400, stall_ms);
            let flat: Vec<u64> = carried.iter().flatten().copied().collect();
            // Up to the last frame; after it the queue conceals (a counted repeat).
            let end = flat
                .iter()
                .position(|&k| k == 79)
                .expect("last frame heard");
            assert!(
                flat[..=end].windows(2).all(|w| w[0] < w[1]),
                "stall {stall_ms} ms: a frame was heard twice or out of order: {carried:?}"
            );
            let unheard = (0..80).filter(|k| !flat.contains(k)).count() as u64;
            if stall_ms <= 340 {
                assert_eq!(unheard, 0, "stall {stall_ms} ms: {carried:?}");
                assert_eq!(
                    (stats.listener_catchup_compressed, stats.listener_skipped),
                    (0, 0),
                    "stall {stall_ms} ms: {stats:?}"
                );
            } else {
                // Beyond the history: the ticks it no longer holds are lost and counted exactly.
                assert!(unheard > 0, "stall {stall_ms} ms must overrun: {carried:?}");
                assert_eq!(
                    unheard, stats.listener_skipped,
                    "stall {stall_ms} ms: {stats:?}"
                );
            }
        }
    }

    #[test]
    fn skipped_pump_slots_are_merged_not_lost() {
        // Five stalls that each leave two slots unrendered (the scratch case that used to jump
        // 157 -> 166 with every counter clean).
        let (carried, stats, _) = run_with_skipped_slots(120, |slot| {
            if [20, 35, 50, 65, 80].contains(&slot) {
                2
            } else {
                0
            }
        });
        let touched: HashSet<u64> = carried.iter().flatten().copied().collect();
        let first = *touched.iter().min().unwrap();
        let last = *touched.iter().max().unwrap();
        let unheard: Vec<u64> = (first..=last).filter(|k| !touched.contains(k)).collect();
        assert!(unheard.is_empty(), "frames never heard: {unheard:?}");
        assert_eq!(stats.listener_skipped, 0);
        assert!(stats.listener_catchup_compressed >= 5, "{stats:?}");
        // Heard indices never go backwards.
        let flat: Vec<u64> = carried.iter().flatten().copied().collect();
        assert!(flat.windows(2).all(|w| w[0] <= w[1]), "{flat:?}");
    }

    #[test]
    fn pathological_stall_skips_are_counted_exactly() {
        // Six unrendered slots after every third render: the listener falls further behind
        // than a merge per render can recover, so it has to jump to the present.
        let (carried, stats, silent_ticks) =
            run_with_skipped_slots(120, |slot| if slot % 3 == 0 { 6 } else { 0 });
        assert!(
            stats.listener_skipped > 0,
            "scenario must overrun: {stats:?}"
        );
        let touched: HashSet<u64> = carried.iter().flatten().copied().collect();
        let first = *touched.iter().min().unwrap();
        let unheard = (first..120).filter(|k| !touched.contains(k)).count() as u64;
        // Every frame that was not heard is counted. The counter may exceed the unheard source
        // frames only by ticks that carried none (prefill and concealment silence, stream end).
        assert!(
            unheard <= stats.listener_skipped,
            "uncounted loss: {stats:?}"
        );
        assert!(
            stats.listener_skipped - unheard <= silent_ticks,
            "{stats:?} silent ticks {silent_ticks}"
        );
    }

    #[test]
    fn remove_input_forgets_stats_and_idle_gap_resyncs_clock() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.push_frame_at("talker", tone_frame(1, 1_000), t0());
        graph.render_output("listener", t0() + ms(2_000));
        // Capped catch-up: not 100 pops for a 2 s idle gap.
        let s = graph.source_stats("talker").unwrap();
        assert!(s.played + s.concealed <= MAX_CATCHUP_TICKS);
        graph.remove_input("talker");
        assert!(graph.source_stats("talker").is_none());
    }

    /// Idle for 500 ms after warm-up renders, then 5 frames arrive bunched and
    /// `renderer` listens paced; returns what it heard and the source stats delta.
    fn idle_then_bunched_burst(
        renderer: &str,
        warm_listener: Option<&str>,
    ) -> (Vec<i16>, SourceStats) {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources(renderer, &["talker".to_string()]);
        // The clock runs (warm-up renders over an empty source), then the pod goes idle.
        let warm = warm_listener.unwrap_or("warmup");
        graph.set_listener_sources(warm, &["talker".to_string()]);
        graph.render_output(warm, t0());
        graph.render_output(warm, t0() + ms(20));
        let before = graph.source_stats("talker").unwrap();
        let t1 = t0() + ms(20 + 500);
        for i in 0..5 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t1);
        }
        let mut heard = Vec::new();
        for k in 0..5u64 {
            let out = graph.render_output(renderer, t1 + ms(20 * k));
            heard.push(first_sample(&out));
        }
        let after = graph.source_stats("talker").unwrap();
        let delta = SourceStats {
            pushed: after.pushed - before.pushed,
            played: after.played - before.played,
            compressed: after.compressed - before.compressed,
            concealed: after.concealed - before.concealed,
            overflow_compressed: after.overflow_compressed - before.overflow_compressed,
            ..after
        };
        (heard, delta)
    }

    #[test]
    fn idle_gap_then_bunched_burst_new_listener_hears_every_frame() {
        let (heard, delta) = idle_then_bunched_burst("fresh", None);
        let expected: Vec<i16> = (0..5)
            .map(|i| first_sample(&graph_pan(1_000 + 100 * i)))
            .collect();
        assert_eq!(heard, expected, "all 5 frames audible, in order");
        assert_eq!(delta.played, 5, "played counts exactly the frames rendered");
        assert_eq!((delta.compressed, delta.concealed, delta.depth), (0, 0, 0));
    }

    #[test]
    fn idle_gap_then_bunched_burst_existing_listener_hears_every_frame() {
        let (heard, delta) = idle_then_bunched_burst("listener", Some("listener"));
        let expected: Vec<i16> = (0..5)
            .map(|i| first_sample(&graph_pan(1_000 + 100 * i)))
            .collect();
        assert_eq!(heard, expected, "all 5 frames audible, in order");
        assert_eq!(delta.played, 5, "played counts exactly the frames rendered");
        assert_eq!((delta.compressed, delta.concealed, delta.depth), (0, 0, 0));
    }

    #[test]
    fn idle_gap_resync_pops_one_tick_not_eight() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        for i in 0..12 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t0());
        }
        graph.render_output("listener", t0() + ms(2_000));
        let s = graph.source_stats("talker").unwrap();
        assert_eq!(s.played + s.concealed, 1, "resync processes one tick");
        assert_eq!(s.depth, 11);
    }

    #[test]
    fn listeners_with_different_render_phases_never_repeat_a_frame() {
        // Two listeners render 14 ms apart on their own timers. After an idle gap the
        // later-phase one ("s") resyncs the clock first; the clock keeps its 20 ms grid, so
        // the earlier-phase one ("l") is on time at its next slot and hears the newest tick.
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        for l in ["s", "l"] {
            graph.set_listener_sources(l, &["talker".to_string()]);
        }
        graph.render_output("s", t0());
        graph.render_output("s", t0() + ms(20));
        let t1 = t0() + ms(20 + 500);
        for i in 0..8 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i as i16), t1);
        }
        graph.render_output("s", t1 + ms(14));
        let mut heard = Vec::new();
        for k in 0..6u64 {
            heard.push(first_sample(&graph.render_output("l", t1 + ms(20 * k))));
            // "s" is due 14 ms after each "l" slot, but "l" fires first in the next slot.
            graph.render_output("s", t1 + ms(14 + 20 * k));
        }
        let expected: Vec<i16> = (0..6)
            .map(|i| first_sample(&graph_pan(1_000 + 100 * i)))
            .collect();
        assert_eq!(heard, expected, "one frame per slot, none repeated");
    }

    /// Every counter that may account for a frame a listener hears again (or never hears).
    fn repeat_counters(graph: &MixGraph) -> [u64; 7] {
        let s = graph.source_stats("talker").unwrap();
        [
            s.played,
            s.concealed,
            s.compressed,
            s.overflow_compressed,
            s.listener_catchup_compressed,
            s.listener_skipped,
            s.listener_repeated,
        ]
    }

    /// Renders `listener` at `now` and records an uncounted repeat: the output is the
    /// listener's previous (non-silent) output again, compared over all samples, and no
    /// counter moved in this render. The whole frame is compared because a concealment frame
    /// (the last frame replayed with a fade) starts with the same sample as that frame but
    /// is a new tick, counted as `concealed` in whichever render popped it.
    fn render_checked(
        graph: &mut MixGraph,
        listener: &str,
        now: Instant,
        last: &mut HashMap<String, Bytes>,
        repeats: &mut Vec<String>,
    ) {
        let before = repeat_counters(graph);
        let out = graph.render_output(listener, now);
        let after = repeat_counters(graph);
        let sample = first_sample(&out);
        let silent = out.pcm.iter().all(|b| *b == 0);
        let prev = last.insert(listener.to_string(), out.pcm.clone());
        if !silent && prev.as_ref() == Some(&out.pcm) && before == after {
            repeats.push(format!(
                "{listener} at +{} ms repeated {sample}",
                now.duration_since(t0()).as_millis()
            ));
        }
    }

    #[test]
    fn a_second_render_in_the_same_tick_is_not_an_uncounted_repeat() {
        // Distinct sample per tick: a frame heard twice shows as the same sample twice.
        let value = |k: u64| 1_000 + 10 * k as i16;

        // (a) One listener renders twice at the same `now`.
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        let mut last = HashMap::new();
        let mut same_now = Vec::new();
        for k in 0..10u64 {
            let at = t0() + ms(20 * k);
            graph.push_frame_at("talker", tone_frame(1, value(k)), at);
            render_checked(&mut graph, "listener", at, &mut last, &mut same_now);
        }
        assert_ne!(
            i16::from_le_bytes([last["listener"][0], last["listener"][1]]),
            0,
            "the talker is heard before the second render"
        );
        render_checked(
            &mut graph,
            "listener",
            t0() + ms(180),
            &mut last,
            &mut same_now,
        );

        // (b) Bunched renders after a stall, as the native mix pump writes them
        // (`PumpScheduler::plan_tick`: the newest four due slots at their own slot times).
        // Two listeners on one graph: "l" on the 20 ms grid, "s" 14 ms later. A 300 ms stall
        // resets the media clock (more than MAX_CATCHUP_TICKS behind); "s" runs its burst
        // first, then "l" runs its burst.
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        for l in ["s", "l"] {
            graph.set_listener_sources(l, &["talker".to_string()]);
        }
        let mut last = HashMap::new();
        let mut bunched = Vec::new();
        for k in 0..20u64 {
            let at = t0() + ms(20 * k);
            graph.push_frame_at("talker", tone_frame(1, value(k)), at);
            render_checked(&mut graph, "l", at, &mut last, &mut bunched);
            render_checked(&mut graph, "s", at + ms(14), &mut last, &mut bunched);
        }
        // Stall: slots 20..=35 fall due at once; the sender's frames arrive bunched.
        let resume = t0() + ms(20 * 35 + 15);
        for k in 20..36u64 {
            graph.push_frame_at("talker", tone_frame(1, value(k)), resume);
        }
        for k in 32..36u64 {
            render_checked(
                &mut graph,
                "s",
                t0() + ms(20 * k + 14),
                &mut last,
                &mut bunched,
            );
        }
        for k in 32..36u64 {
            render_checked(&mut graph, "l", t0() + ms(20 * k), &mut last, &mut bunched);
        }
        for k in 36..44u64 {
            let at = t0() + ms(20 * k);
            graph.push_frame_at("talker", tone_frame(1, value(k)), at);
            render_checked(&mut graph, "l", at, &mut last, &mut bunched);
            render_checked(&mut graph, "s", at + ms(14), &mut last, &mut bunched);
        }

        assert!(
            same_now.is_empty() && bunched.is_empty(),
            "uncounted repeats: same now {same_now:?}, bunched after a stall {bunched:?}"
        );
    }

    #[test]
    fn newest_before_cursor_is_counted() {
        // Three pumps on staggered phases (0, 7 and 14 ms). After a stall "c" writes its burst
        // first and resyncs the clock; "a" planned its burst earlier, so its first slots lie
        // before the resync point (`newest < cursor`): no new tick for them.
        let value = |k: u64| 1_000 + 10 * k as i16;
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        let pumps = [("a", 0u64), ("b", 7), ("c", 14)];
        for (id, _) in pumps {
            graph.set_listener_sources(id, &["talker".to_string()]);
        }
        let mut last = HashMap::new();
        let mut repeats = Vec::new();
        for k in 0..20u64 {
            let at = t0() + ms(20 * k);
            graph.push_frame_at("talker", tone_frame(1, value(k)), at);
            for (id, phase) in pumps {
                render_checked(&mut graph, id, at + ms(phase), &mut last, &mut repeats);
            }
        }
        let resume = t0() + ms(20 * 35 + 15);
        for k in 20..36u64 {
            graph.push_frame_at("talker", tone_frame(1, value(k)), resume);
        }
        let before = graph.source_stats("talker").unwrap().listener_repeated;
        for (id, phase, slots) in [("c", 14, 32..36u64), ("a", 0, 30..34), ("b", 7, 32..36)] {
            for k in slots {
                render_checked(
                    &mut graph,
                    id,
                    t0() + ms(20 * k + phase),
                    &mut last,
                    &mut repeats,
                );
            }
        }
        let repeated = graph.source_stats("talker").unwrap().listener_repeated - before;
        assert!(
            repeated > 0,
            "a burst slot before the cursor repeats, counted"
        );
        assert!(repeats.is_empty(), "uncounted repeats: {repeats:?}");
    }

    #[test]
    fn first_render_of_a_listener_is_not_a_repeat() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        for l in ["a", "b"] {
            graph.set_listener_sources(l, &["talker".to_string()]);
        }
        for k in 0..5u64 {
            let at = t0() + ms(20 * k);
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 10 * k as i16), at);
            graph.render_output("a", at);
        }
        // "b" joins in the tick "a" just rendered: it hears that tick for the first time.
        graph.render_output("b", t0() + ms(80));
        assert_eq!(graph.source_stats("talker").unwrap().listener_repeated, 0);
    }

    /// Join semantics at a talkspurt start, as in the session-pod continuity run (two pumps on
    /// one graph, mix-minus): "s" talks and also renders its own mix just before each 20 ms
    /// grid boundary; "l" renders 0.3 ms after the boundary. Three frames arrive in one push.
    /// `l_rendered_before` says whether "l" rendered once before the push. Returns the first
    /// samples "l" heard (from its first render on), its accounting log of "s", and whether
    /// its cursor sat on the newest tick after its first render.
    fn run_join_at_onset(l_rendered_before: bool) -> (Vec<i16>, Vec<AccountingEntry>, bool) {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("s");
        graph.add_input("l");
        graph.set_listener_sources("s", &["l".to_string()]);
        graph.set_listener_sources("l", &["s".to_string()]);
        // The listener's warm-up frame sets the media clock grid at t0.
        graph.push_frame_at("l", tone_frame(1, 7), t0());
        let s_at = |k: u64| t0() + ms(20 * k) - Duration::from_micros(200);
        let l_at = |k: u64| t0() + ms(20 * k) + Duration::from_micros(300);
        let mut heard = Vec::new();
        for k in 1..=5u64 {
            graph.render_output("s", s_at(k));
            if l_rendered_before && k == 5 {
                heard.push(first_sample(&graph.render_output("l", l_at(k))));
            }
        }
        // Onset: markers 0, 1, 2 (amplitudes 1000, 1100, 1200) in one 60 ms packet.
        let push = t0() + ms(101);
        for i in 0..3i16 {
            graph.push_frame_at("s", tone_frame(1, 1_000 + 100 * i), push);
        }
        let mut cursor_on_newest = false;
        for k in 6..=9u64 {
            graph.render_output("s", s_at(k));
            heard.push(first_sample(&graph.render_output("l", l_at(k))));
            if k == 6 {
                cursor_on_newest = graph.listener_ticks.get("l") == Some(&graph.tick_count);
            }
        }
        (heard, graph.accounting_log("l", "s"), cursor_on_newest)
    }

    /// Documentation test, green on current code: it pins join semantics rather than a bug.
    /// A listener's first render hears the newest tick only (cursor = newest, logged as
    /// nothing). Ticks another listener's render popped before it are not part of its stream:
    /// they are neither heard nor named by the accounting. The session-pod continuity test lost
    /// markers 0-1 this way when its burst started before the listener's pump first rendered
    /// (a test-setup race, fixed there by waiting for that first render). A change to these
    /// semantics must fail here.
    #[test]
    fn a_listener_joining_after_the_onset_tick_hears_from_the_newest_tick() {
        let marker = |i: i16| first_sample(&graph_pan(1_000 + 100 * i));
        // The queue runs dry after the 3 frames (a concealment, logged); nothing else.
        let lost = |log: &[AccountingEntry]| -> Vec<AccountingEntry> {
            log.iter()
                .filter(|e| e.reason != AccountingReason::Concealed)
                .cloned()
                .collect()
        };
        let (heard, log, cursor_on_newest) = run_join_at_onset(false);
        assert!(
            cursor_on_newest,
            "a first render puts the cursor on the newest tick"
        );
        assert_eq!(
            heard[0],
            marker(1),
            "first render hears the newest tick (marker 1)"
        );
        assert_eq!(heard[1], marker(2));
        assert!(
            !heard.contains(&marker(0)),
            "marker 0 was popped before the join"
        );
        assert!(lost(&log).is_empty(), "the join names nothing: {log:?}");

        // The same onset after one earlier render of "l": every marker is heard alone.
        let (heard, log, _) = run_join_at_onset(true);
        // heard[0] is the render before the push; the next three renders hear the markers.
        assert_eq!(heard[1..4], [marker(0), marker(1), marker(2)]);
        assert!(lost(&log).is_empty(), "{log:?}");
    }

    /// Two pumps 14 ms apart in phase ("l" at 0, "s" at 14 ms) through 20 stalls of
    /// 200-400 ms (fixed seed). After each stall every pump writes the newest four due slots
    /// at their own slot times (`PumpScheduler::plan_tick`), in a random order unless
    /// `s_first`; the sender's frames arrive bunched. Returns the talker's stats, the
    /// uncounted repeats and how many bursts "l" wrote first.
    fn run_stalled_pumps(s_first: bool) -> (SourceStats, Vec<String>, u64) {
        let value = |k: u64| 1_000 + 10 * (k % 2_000) as i16;
        let mut seed: u64 = 0x5eed_0004;
        let mut rand = |lo: u64, hi: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            lo + (seed >> 33) % (hi - lo + 1)
        };
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        let pumps = [("l", 0u64), ("s", 14u64)];
        for (id, _) in pumps {
            graph.set_listener_sources(id, &["talker".to_string()]);
        }
        let mut next_slot = [0u64; 2];
        let mut next_push = 0u64;
        let mut last = HashMap::new();
        let mut repeats = Vec::new();
        let mut l_first = 0;
        let mut wall = 0u64;
        for _ in 0..20 {
            let stall_at = wall + 20 * rand(10, 30);
            // Paced until the stall: every event in time order, a push before a render.
            loop {
                let push_at = 20 * next_push;
                let (p, at) = (0..2)
                    .map(|p| (p, 20 * next_slot[p] + pumps[p].1))
                    .min_by_key(|&(_, at)| at)
                    .unwrap();
                if push_at.min(at) >= stall_at {
                    break;
                }
                if push_at <= at {
                    let frame = tone_frame(1, value(next_push));
                    graph.push_frame_at("talker", frame, t0() + ms(push_at));
                    next_push += 1;
                } else {
                    render_checked(
                        &mut graph,
                        pumps[p].0,
                        t0() + ms(at),
                        &mut last,
                        &mut repeats,
                    );
                    next_slot[p] += 1;
                }
            }
            let resume = stall_at + rand(200, 400);
            while 20 * next_push <= resume {
                let frame = tone_frame(1, value(next_push));
                graph.push_frame_at("talker", frame, t0() + ms(resume));
                next_push += 1;
            }
            // Drawn in both modes so the stall schedule is the same.
            let drawn = rand(0, 1) as usize;
            let first = if s_first { 1 } else { drawn };
            if first == 0 {
                l_first += 1;
            }
            for p in [first, 1 - first] {
                let (id, phase) = pumps[p];
                let due_end = (resume - phase) / 20 + 1;
                for k in next_slot[p].max(due_end.saturating_sub(4))..due_end {
                    render_checked(
                        &mut graph,
                        id,
                        t0() + ms(20 * k + phase),
                        &mut last,
                        &mut repeats,
                    );
                }
                next_slot[p] = next_slot[p].max(due_end);
            }
            wall = resume;
        }
        (graph.source_stats("talker").unwrap(), repeats, l_first)
    }

    #[test]
    fn stalled_pumps_on_two_phases_never_repeat() {
        // Random burst order: when "l" writes its burst first, it resyncs the clock on its own
        // grid point, and the resync processes one tick. The oldest slot of the burst "s"
        // writes next can lie before that grid point (resume 0-13 ms after a grid point), so
        // no tick exists for it: that render repeats the last heard tick, counted as
        // `listener_repeated`. At most one such render per stall where "l" wrote first; with
        // this seed it happens twice (resume 5 and 6 ms after a grid point).
        let (stats, repeats, l_first) = run_stalled_pumps(false);
        assert!(repeats.is_empty(), "uncounted repeats: {repeats:?}");
        assert!(
            stats.listener_repeated <= l_first,
            "{stats:?} l first {l_first}"
        );
        assert_eq!(stats.listener_repeated, 2, "{stats:?}");

        // "s" first, same stall schedule: the grid kept by the resync leaves a tick for
        // every burst slot of both pumps, so no render repeats.
        let (stats, repeats, _) = run_stalled_pumps(true);
        assert!(repeats.is_empty(), "uncounted repeats: {repeats:?}");
        assert_eq!(stats.listener_repeated, 0, "{stats:?}");
    }

    fn skipped_seqs(log: &[AccountingEntry]) -> HashSet<u64> {
        log.iter()
            .filter_map(|e| match (e.reason, e.seqs) {
                (AccountingReason::Skipped, AccountingSeqs::Range { first, last }) => {
                    Some(first..=last)
                }
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[test]
    fn accounting_names_every_frame_the_listener_skipped() {
        // As `listener_returning_after_a_history_overrun_jumps_once`: frame k has push seq k.
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..62u64)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut heard: HashSet<u64> = HashSet::new();
        for slot in 0..=60u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            graph.render_output("driver", t0() + ms(20 * slot + 3));
            if (1..=10).contains(&slot) || (40..=60).contains(&slot) {
                let out = graph.render_output("listener", t0() + ms(20 * slot + 7));
                heard.extend(indices_in(&out, &table));
            }
        }
        let first = *heard.iter().min().unwrap();
        let last = *heard.iter().max().unwrap();
        let unheard: HashSet<u64> = (first..=last).filter(|k| !heard.contains(k)).collect();
        let log = graph.accounting_log("listener", "talker");
        let skipped = skipped_seqs(&log);
        let stats = graph.source_stats("talker").unwrap();
        assert!(stats.listener_skipped > 0, "scenario must skip: {stats:?}");
        assert_eq!(skipped, unheard, "{log:?}");
        assert!(heard.is_disjoint(&skipped), "{log:?}");
        assert!(
            graph.accounting_log("driver", "talker").is_empty(),
            "the on-time listener missed nothing"
        );
    }

    /// Push seqs named by a merged pair (either side may be the one not heard).
    fn merged_sides(log: &[AccountingEntry]) -> HashSet<u64> {
        log.iter()
            .filter_map(|e| match (e.reason, e.seqs) {
                (AccountingReason::Merged, AccountingSeqs::Pair { older, newer }) => {
                    Some([older, newer])
                }
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// Listener on time for slots 1-10, absent for 11-39, one render `behind` ticks behind the
    /// clock at slot 40, then on time up to 60 (frame k has push seq k). Returns the heard
    /// indices, the listener's log, `listener_skipped` before and after the late render, and
    /// what the late render alone logged against what it must log.
    #[allow(clippy::type_complexity)]
    fn run_late_return(
        behind: u64,
    ) -> (
        HashSet<u64>,
        Vec<AccountingEntry>,
        u64,
        u64,
        (Vec<AccountingEntry>, Vec<AccountingEntry>),
    ) {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..62u64)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut heard: HashSet<u64> = HashSet::new();
        let (mut before, mut after) = (0, 0);
        // The on-time driver hears one tick per slot: `driver_heard[s]` is the tick of slot s.
        let mut driver_heard: Vec<Option<u64>> = Vec::new();
        let mut late = (Vec::new(), Vec::new());
        let (mut log_len, mut first) = (0, 0);
        for slot in 0..=60u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            let out = graph.render_output("driver", t0() + ms(20 * slot + 3));
            driver_heard.push(indices_in(&out, &table).first().copied());
            if slot == 40 {
                log_len = graph.accounting_log("listener", "talker").len();
                first = heard.iter().max().unwrap() + 1;
            }
            let at = if slot == 40 {
                before = graph.source_stats("talker").unwrap().listener_skipped;
                Some(20 * slot + 7 - 20 * behind)
            } else if (1..=10).contains(&slot) || (41..=60).contains(&slot) {
                Some(20 * slot + 7)
            } else {
                None
            };
            if let Some(at) = at {
                let out = graph.render_output("listener", t0() + ms(at));
                heard.extend(indices_in(&out, &table));
            }
            if slot == 40 {
                after = graph.source_stats("talker").unwrap().listener_skipped;
                // The oldest held tick at slot 40 is the one the driver heard at slot 23
                // (HISTORY_TICKS - 1 = 17 slots earlier): the late render skips everything
                // after the last heard frame up to just before it.
                let oldest_held = driver_heard[40 - (HISTORY_TICKS - 1)].unwrap();
                late = (
                    graph.accounting_log("listener", "talker")[log_len..].to_vec(),
                    vec![AccountingEntry {
                        reason: AccountingReason::Skipped,
                        seqs: AccountingSeqs::Range {
                            first,
                            last: oldest_held - 1,
                        },
                    }],
                );
            }
        }
        (
            heard,
            graph.accounting_log("listener", "talker"),
            before,
            after,
            late,
        )
    }

    fn assert_every_unheard_frame_named(heard: &HashSet<u64>, log: &[AccountingEntry]) {
        let skipped = skipped_seqs(log);
        assert!(heard.is_disjoint(&skipped), "heard and skipped: {log:?}");
        let named: HashSet<u64> = skipped.union(&merged_sides(log)).copied().collect();
        let first = *heard.iter().min().unwrap();
        let last = *heard.iter().max().unwrap();
        let missing: Vec<u64> = (first..=last)
            .filter(|k| !heard.contains(k) && !named.contains(k))
            .collect();
        assert!(
            missing.is_empty(),
            "unheard, not named: {missing:?} {log:?}"
        );
    }

    #[test]
    fn accounting_skip_to_oldest_held_names_every_unheard_frame() {
        // 12 ticks behind: the landing tick is held and `newest - oldest_held` is below
        // MAX_CATCHUP_TICKS, so the render hears the oldest held tick.
        let (heard, log, before, after, (logged, expected)) = run_late_return(12);
        assert!(
            after > before,
            "the late render must skip ({before} -> {after})"
        );
        assert_eq!(logged, expected, "the late render's own entry");
        assert_every_unheard_frame_named(&heard, &log);
    }

    #[test]
    fn accounting_skip_beyond_history_names_every_unheard_frame() {
        // 20 ticks behind: the landing tick is older than the history (`newest < oldest_held`),
        // so the render plays silence.
        let (heard, log, before, after, (logged, expected)) = run_late_return(20);
        assert!(
            after > before,
            "the late render must skip ({before} -> {after})"
        );
        assert_eq!(logged, expected, "the late render's own entry");
        assert_every_unheard_frame_named(&heard, &log);
    }

    #[test]
    fn accounting_off_records_nothing_and_allocates_no_ring() {
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        // Overflow and compress at the queue, then a listener that merges and skips.
        for k in 0..60u64 {
            graph.push_frame_at("talker", tone_frame(1, marker_amp(k)), t0());
        }
        for slot in 1..=60u64 {
            graph.render_output("a", t0() + ms(20 * slot));
            if ![20, 21, 30, 31, 32, 40].contains(&slot) && !(45..55).contains(&slot) {
                graph.render_output("b", t0() + ms(20 * slot + 7));
            }
        }
        let stats = graph.source_stats("talker").unwrap();
        assert!(stats.overflow_compressed > 0, "{stats:?}");
        assert!(stats.compressed > 0, "{stats:?}");
        assert!(stats.listener_catchup_compressed > 0, "{stats:?}");
        assert!(stats.listener_skipped > 0, "{stats:?}");
        assert!(graph.accounting_log("a", "talker").is_empty());
        assert!(graph.accounting_log("b", "talker").is_empty());
        let slot = graph.inputs.get("talker").unwrap();
        assert_eq!(slot.queue.accounting_capacity(), 0, "queue ring allocated");
        assert!(slot.listeners.is_empty(), "listener accounting allocated");
    }

    #[test]
    fn accounting_heard_hi_follows_the_last_tick_the_listener_heard() {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        assert_eq!(graph.accounting_heard_hi("listener", "talker"), None);
        for i in 0..3i16 {
            graph.push_frame_at("talker", tone_frame(1, 1_000 + 100 * i), t0());
        }
        let mut his = Vec::new();
        for k in 1..=5u64 {
            graph.render_output("listener", t0() + ms(20 * k));
            his.push(graph.accounting_heard_hi("listener", "talker"));
        }
        // Prefill, then seqs 0, 1, 2 one per tick; a concealment after the last keeps it.
        assert_eq!(his.last().copied().flatten(), Some(2), "{his:?}");
        assert!(his.windows(2).all(|w| w[0] <= w[1]), "{his:?}");
        assert_eq!(graph.accounting_heard_hi("other", "talker"), None);
    }

    #[test]
    fn accounting_logs_each_listener_merge_as_one_pair() {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let table: HashMap<i16, u64> = (0..80u64)
            .map(|k| (first_sample(&graph_pan(marker_amp(k))), k))
            .collect();
        let mut merged_outputs: Vec<(u64, u64)> = Vec::new();
        for slot in 0..=70u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            graph.render_output("driver", t0() + ms(20 * slot + 3));
            if ![20, 21, 40, 41].contains(&slot) {
                let out = graph.render_output("listener", t0() + ms(20 * slot + 7));
                if let [a, b] = indices_in(&out, &table)[..] {
                    merged_outputs.push((a, b));
                }
            }
        }
        let stats = graph.source_stats("talker").unwrap();
        let pairs: Vec<(u64, u64)> = graph
            .accounting_log("listener", "talker")
            .iter()
            .map(|e| match (e.reason, e.seqs) {
                (AccountingReason::Merged, AccountingSeqs::Pair { older, newer }) => (older, newer),
                other => panic!("unexpected entry {other:?}"),
            })
            .collect();
        assert!(stats.listener_catchup_compressed >= 2, "{stats:?}");
        assert_eq!(pairs.len() as u64, stats.listener_catchup_compressed);
        assert_eq!(pairs, merged_outputs);
        assert!(pairs.iter().all(|(o, n)| *n == o + 1), "{pairs:?}");
    }

    #[test]
    fn accounting_logs_queue_compress_and_overflow_for_every_listener() {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        for k in 0..60u64 {
            graph.push_frame_at("talker", tone_frame(1, marker_amp(k)), t0());
        }
        for slot in 1..=60u64 {
            graph.render_output("a", t0() + ms(20 * slot));
            graph.render_output("b", t0() + ms(20 * slot + 1));
        }
        let stats = graph.source_stats("talker").unwrap();
        assert_eq!(stats.overflow_compressed, 10, "{stats:?}");
        assert!(stats.compressed > 0, "{stats:?}");
        let log_a = graph.accounting_log("a", "talker");
        assert_eq!(log_a, graph.accounting_log("b", "talker"));
        let count = |reason| log_a.iter().filter(|e| e.reason == reason).count() as u64;
        assert_eq!(count(AccountingReason::Overflow), stats.overflow_compressed);
        assert_eq!(count(AccountingReason::Compressed), stats.compressed);
        // The first overflow merges the two oldest frames (seqs 0 and 1) when seq 50 arrives.
        assert_eq!(log_a[0].seqs, AccountingSeqs::Pair { older: 0, newer: 1 });
        // The drained queue then underruns: those entries are concealment positions.
        assert!(log_a
            .iter()
            .all(|e| matches!(e.seqs, AccountingSeqs::Pair { .. })
                || e.reason == AccountingReason::Concealed));
    }

    #[test]
    fn concealment_records_only_its_position() {
        let mut graph = MixGraph::new();
        graph.set_accounting(true);
        graph.add_input("talker");
        for slot in 0..20u64 {
            graph.push_frame_at(
                "talker",
                tone_frame(1, marker_amp(slot)),
                t0() + ms(20 * slot),
            );
            graph.render_output("listener", t0() + ms(20 * slot + 3));
        }
        for slot in 20..30u64 {
            graph.render_output("listener", t0() + ms(20 * slot + 3));
        }
        let stats = graph.source_stats("talker").unwrap();
        assert!(stats.concealed >= 1, "{stats:?}");
        // No frame is named as not heard: the log holds only the concealments' positions.
        let log = graph.accounting_log("listener", "talker");
        assert_eq!(log.len() as u64, stats.concealed, "{log:?}");
        assert!(log.iter().all(|e| e.reason == AccountingReason::Concealed
            && matches!(e.seqs, AccountingSeqs::After { after: Some(_) })));
    }
}
