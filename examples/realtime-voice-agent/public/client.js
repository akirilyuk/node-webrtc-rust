/**
 * Browser side of the realtime voice agent demo.
 *
 * Joins a signaling room, answers the server's offer with the microphone attached, and plays
 * the agent's audio on #agent-audio. Signaling is plain JSON over a WebSocket.
 */

const SERVER_PEER_ID = 'realtime-agent-server'
const ICE_SERVERS = [{ urls: 'stun:stun.l.google.com:19302' }]

const roomInput = document.getElementById('room')
const connectButton = document.getElementById('connect')
const disconnectButton = document.getElementById('disconnect')
const statusEl = document.getElementById('status')
const audioEl = document.getElementById('agent-audio')

let ws = null
let clientId = null
let room = null
let pc = null
let micStream = null
let pendingIce = []

connectButton.addEventListener('click', () => void connect())
disconnectButton.addEventListener('click', () => disconnect())

function setStatus(text) {
  statusEl.textContent = text
}

function send(message) {
  if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message))
}

async function connect() {
  if (ws) return
  room = roomInput.value.trim() || 'demo'
  clientId = `client-${Math.random().toString(36).slice(2, 10)}`
  connectButton.disabled = true
  setStatus(`Preparing room "${room}"...`)

  // The server creates the agent for this room before the browser joins.
  const response = await fetch('/api/rooms', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ room }),
  })
  if (!response.ok) {
    setStatus('The server could not start the agent. Check its terminal.')
    connectButton.disabled = false
    return
  }

  try {
    micStream = await navigator.mediaDevices.getUserMedia({ audio: true, video: false })
  } catch {
    setStatus('Microphone permission denied')
    connectButton.disabled = false
    return
  }

  ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws`)
  ws.onopen = () => {
    send({ type: 'join', room, peerId: clientId })
    setStatus('Joined. Waiting for the server offer...')
    disconnectButton.disabled = false
  }
  ws.onmessage = (event) => void onSignal(JSON.parse(event.data))
  ws.onclose = () => disconnect()
}

function disconnect() {
  pc?.close()
  pc = null
  pendingIce = []
  micStream?.getTracks().forEach((track) => track.stop())
  micStream = null
  ws?.close()
  ws = null
  audioEl.srcObject = null
  connectButton.disabled = false
  disconnectButton.disabled = true
  setStatus('Disconnected')
}

async function onSignal(message) {
  if (message.peerId !== SERVER_PEER_ID) return
  if (message.type === 'offer') await onOffer(message.sdp)
  if (message.type === 'ice-candidate' && message.candidate?.candidate) {
    if (pc?.remoteDescription) await pc.addIceCandidate(message.candidate)
    else pendingIce.push(message.candidate)
  }
}

async function onOffer(sdp) {
  if (pc) return
  pc = new RTCPeerConnection({ iceServers: ICE_SERVERS })
  pc.ontrack = (event) => {
    if (event.track.kind !== 'audio') return
    audioEl.srcObject = event.streams[0] ?? new MediaStream([event.track])
    void audioEl.play().catch(() => undefined)
  }
  pc.onicecandidate = (event) => {
    if (event.candidate) {
      send({
        type: 'ice-candidate',
        room,
        peerId: clientId,
        targetPeerId: SERVER_PEER_ID,
        candidate: event.candidate.toJSON(),
      })
    }
  }
  pc.onconnectionstatechange = () => {
    if (pc?.connectionState === 'connected') setStatus('Connected. Say something.')
  }

  await pc.setRemoteDescription(sdp)
  for (const candidate of pendingIce) await pc.addIceCandidate(candidate)
  pendingIce = []
  // Add the microphone after the remote description so it reuses the offered audio m-line.
  for (const track of micStream.getAudioTracks()) pc.addTrack(track, micStream)

  const answer = await pc.createAnswer()
  await pc.setLocalDescription(answer)
  // Wait for ICE gathering so the answer carries all candidates (the server does not trickle back).
  if (pc.iceGatheringState !== 'complete') {
    await new Promise((resolve) => {
      pc.addEventListener('icegatheringstatechange', () => {
        if (pc.iceGatheringState === 'complete') resolve()
      })
    })
  }
  send({
    type: 'answer',
    room,
    peerId: clientId,
    targetPeerId: SERVER_PEER_ID,
    sdp: pc.localDescription,
  })
  setStatus('Answer sent. Finishing ICE...')
}
