import {
  jsQuatIdentity,
  jsVec3Zero,
  JsMixGraph,
  type JsClientPose,
  type JsDistanceParams,
  type JsMixPlacement,
} from '@node-webrtc-rust/bindings'

import type { LocalAudioTrack } from '../LocalAudioTrack.js'
import type {
  ClientPose,
  DistanceParams,
  MixPlacement,
  MixStats,
  NativePumpStats,
  Quat,
  Vec3,
} from './types.js'

function toJsPlacement(placement: MixPlacement): JsMixPlacement {
  return placement as JsMixPlacement
}

function fromJsPlacement(placement: JsMixPlacement): MixPlacement {
  return placement as MixPlacement
}

function toJsPose(pose: ClientPose): JsClientPose {
  return {
    position: pose.position,
    orientation: pose.orientation,
  }
}

function fromJsPose(pose: JsClientPose): ClientPose {
  return {
    position: pose.position,
    orientation: pose.orientation,
  }
}

function toJsDistanceParams(params: DistanceParams): JsDistanceParams {
  return {
    referenceDistance: params.referenceDistance,
    maxDistance: params.maxDistance,
    rolloff: params.rolloff,
  }
}

function fromJsDistanceParams(params: JsDistanceParams): DistanceParams {
  return {
    referenceDistance: params.referenceDistance,
    maxDistance: params.maxDistance,
    rolloff: params.rolloff,
  }
}

/** Control handle for a conference mix graph (poses, groups, mutes, placements). */
export class AudioMixGraph {
  constructor(private readonly native: JsMixGraph = new JsMixGraph()) {}

  /** @internal Native handle for tests and future native helpers. */
  getNativeGraph(): JsMixGraph {
    return this.native
  }

  addInput(participantId: string): void {
    this.native.addInput(participantId)
  }

  removeInput(participantId: string): void {
    this.native.removeInput(participantId)
  }

  setMixingEnabled(enabled: boolean): void {
    this.native.setMixingEnabled(enabled)
  }

  mixingEnabled(): boolean {
    return this.native.mixingEnabled()
  }

  setGlobalMute(target: string, muted: boolean): void {
    this.native.setGlobalMute(target, muted)
  }

  isGloballyMuted(target: string): boolean {
    return this.native.isGloballyMuted(target)
  }

  setListenerMute(listener: string, target: string, muted: boolean): void {
    this.native.setListenerMute(listener, target, muted)
  }

  isListenerMuted(listener: string, target: string): boolean {
    return this.native.isListenerMuted(listener, target)
  }

  /**
   * Restricts `listener` to hear only `sources`. An empty array means the listener hears
   * nobody (fail closed); use `clearListenerRoutes` to return to hear-everyone.
   */
  setListenerSources(listener: string, sources: string[]): void {
    this.native.setListenerSources(listener, sources)
  }

  listenerSources(listener: string): string[] | null {
    return this.native.listenerSources(listener) ?? null
  }

  clearListenerRoutes(listener: string): void {
    this.native.clearListenerRoutes(listener)
  }

  setPose(participantId: string, pose: ClientPose): void {
    this.native.setPose(participantId, toJsPose(pose))
  }

  clearPose(participantId: string): void {
    this.native.clearPose(participantId)
  }

  pose(participantId: string): ClientPose | null {
    const pose = this.native.pose(participantId)
    return pose ? fromJsPose(pose) : null
  }

  setPositionalEnabled(enabled: boolean): void {
    this.native.setPositionalEnabled(enabled)
  }

  positionalEnabled(): boolean {
    return this.native.positionalEnabled()
  }

  setDefaultMixPlacement(placement: MixPlacement): void {
    this.native.setDefaultMixPlacement(toJsPlacement(placement))
  }

  defaultMixPlacement(): MixPlacement {
    return fromJsPlacement(this.native.defaultMixPlacement())
  }

  setTtsMixPlacement(placement: MixPlacement): void {
    this.native.setTtsMixPlacement(toJsPlacement(placement))
  }

  setSourceMixPlacement(participantId: string, placement: MixPlacement): void {
    this.native.setSourceMixPlacement(participantId, toJsPlacement(placement))
  }

  clearSourceMixPlacement(participantId: string): void {
    this.native.clearSourceMixPlacement(participantId)
  }

  sourceMixPlacement(participantId: string): MixPlacement | undefined {
    const placement = this.native.sourceMixPlacement(participantId)
    return placement != null ? fromJsPlacement(placement) : undefined
  }

  ttsMixPlacement(): MixPlacement {
    return fromJsPlacement(this.native.ttsMixPlacement())
  }

  setTtsPose(participantId: string, pose: ClientPose): void {
    this.native.setTtsPose(participantId, toJsPose(pose))
  }

  clearTtsPose(participantId: string): void {
    this.native.clearTtsPose(participantId)
  }

  ttsPose(participantId: string): ClientPose | undefined {
    const pose = this.native.ttsPose(participantId)
    return pose ? fromJsPose(pose) : undefined
  }

  setDistanceParams(params: DistanceParams): void {
    this.native.setDistanceParams(toJsDistanceParams(params))
  }

  distanceParams(): DistanceParams {
    return fromJsDistanceParams(this.native.distanceParams())
  }

  setGroupMembers(groupId: string, members: string[]): void {
    this.native.setGroupMembers(groupId, members)
  }

  moveToGroup(participantId: string, groupId: string): void {
    this.native.moveToGroup(participantId, groupId)
  }

  removeFromGroup(participantId: string): void {
    this.native.removeFromGroup(participantId)
  }

  /**
   * Queues a 20 ms stereo PCM frame for a participant (3840 bytes @ 48 kHz).
   *
   * Frames go into an adaptive per-source FIFO and play one per 20 ms render tick, so
   * bunched or jittered pushes are buffered rather than overwritten. The queue starts
   * playing after a 40 to 160 ms prefill; a backlog is time-compressed and gaps are
   * concealed, both counted in {@link AudioMixGraph.mixStats}.
   */
  pushFrame(participantId: string, pcm: Buffer): void {
    this.native.pushFrame(participantId, pcm)
  }

  /**
   * Renders mixed stereo PCM for `listenerId` (3840 bytes); call once per 20 ms tick.
   *
   * `atMs` is the scheduled render time on a monotonic millisecond clock
   * (`performance.now()`). Renders with the same value hear the same tick; `atMs + 20`
   * plays the next frame, so a late timer that fires twice back-to-back never repeats a
   * frame. Omit it to render at the moment of the call.
   */
  renderOutput(listenerId: string, atMs?: number): Buffer {
    return this.native.renderOutput(listenerId, atMs)
  }

  /** Queue counters and depth/target for a source, or `null` when it is not registered. */
  mixStats(participantId: string): MixStats | null {
    return this.native.mixStats(participantId) ?? null
  }

  /**
   * @internal Test-only, not public API: turns the mix accounting read by
   * {@link AudioMixGraph.__testMixAccountingLog} on or off (off by default).
   */
  __testSetMixAccounting(enabled: boolean): void {
    this.native.__testSetMixAccounting(enabled)
  }

  /**
   * @internal Test-only, not public API: pushed frames of `sourceId` that `listenerId` did not
   * hear on its own (queue merges plus that listener's merges and skips), from bounded rings.
   * Used by the mix continuity tests to attribute every missing frame.
   */
  __testMixAccountingLog(
    listenerId: string,
    sourceId: string,
  ): Array<{ reason: string; kind: string; a: number; b: number }> {
    return this.native.__testMixAccountingLog(listenerId, sourceId)
  }

  /**
   * @internal Test-only, not public API: highest push seq of `sourceId` at or before the last
   * tick `listenerId` heard of it; `null` before that or with the accounting off.
   */
  __testMixHeardHi(listenerId: string, sourceId: string): number | null {
    return this.native.__testMixHeardHi(listenerId, sourceId) ?? null
  }

  /** Pans a TTS frame for `listenerId` using the graph's TTS pose or placement. */
  panTtsFrame(pcm: Buffer, listenerId: string): Buffer {
    return this.native.panTtsFrame(pcm, listenerId)
  }

  /**
   * Starts the native mix pump for `listenerId`: a Rust task that becomes the sole writer of
   * `pcOutbound`. TTS written to `ttsSidecar` (including the VoiceAgent drain) feeds its queue.
   */
  startNativePump(
    listenerId: string,
    pcOutbound: LocalAudioTrack,
    ttsSidecar: LocalAudioTrack,
  ): void {
    this.native.startNativePump(listenerId, pcOutbound.native, ttsSidecar.native)
  }

  /** Stops the native pump and detaches its TTS sink from the sidecar when given. */
  stopNativePump(listenerId: string, ttsSidecar?: LocalAudioTrack): void {
    this.native.stopNativePump(listenerId, ttsSidecar?.native)
  }

  /** Pauses the native pump and waits (bounded) for the in-flight write. */
  async pauseNativePump(listenerId: string): Promise<void> {
    await this.native.pauseNativePump(listenerId)
  }

  resumeNativePump(listenerId: string): void {
    this.native.resumeNativePump(listenerId)
  }

  /** Writes `frames` mixed frames (queued TTS or silence); `paced` spaces them 20 ms apart. */
  async burstNativePump(listenerId: string, frames: number, paced: boolean): Promise<void> {
    await this.native.burstNativePump(listenerId, frames, paced)
  }

  /** Discards queued native TTS; returns the number of frames discarded. */
  discardNativeTts(listenerId: string): number {
    return this.native.discardNativeTts(listenerId)
  }

  /** Native pump counters, or `null` when no pump runs for the listener. */
  nativePumpStats(listenerId: string): NativePumpStats | null {
    return this.native.nativePumpStats(listenerId) ?? null
  }
}

/** Origin position for pose setup. */
export function vec3Zero(): Vec3 {
  return jsVec3Zero()
}

/** Identity quaternion for pose setup. */
export function quatIdentity(): Quat {
  return jsQuatIdentity()
}

export type {
  ClientPose,
  DistanceParams,
  MixPlacement,
  MixStats,
  NativePumpStats,
  Quat,
  Vec3,
} from './types.js'
export { MIX_PLACEMENT } from './types.js'
