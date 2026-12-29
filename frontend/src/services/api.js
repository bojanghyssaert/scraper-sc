/**
 * SoundCloud Downloader Desktop API service (Tauri v2 IPC).
 * Alle communicatie verloopt rechtstreeks via Rust-commando's, Tauri Channels
 * en het native bestandsdialoog zonder HTTP-server.
 */

import { Channel, invoke } from '@tauri-apps/api/core'
import { save } from '@tauri-apps/plugin-dialog'

/**
 * Normaliseert een Rust CommandError naar een JS Error met .isDrm, .status en .detail.
 */
function buildTauriError(rawErr, fallbackMessage, targetUrl = '') {
  if (rawErr && typeof rawErr === 'object') {
    const detailMsg = typeof rawErr.message === 'string' ? rawErr.message : ''
    const isDrm = Boolean(rawErr.is_drm) || rawErr.code === 'DRM' || detailMsg.toLowerCase().includes('drm')
    const error = new Error(detailMsg || fallbackMessage)
    error.status = rawErr.status || (isDrm ? 403 : 400)
    error.isDrm = isDrm
    error.detail = detailMsg
    if (targetUrl) error.targetUrl = targetUrl
    return error
  }

  const msg = typeof rawErr === 'string' ? rawErr : fallbackMessage
  const error = new Error(msg)
  error.isDrm = msg.toLowerCase().includes('drm')
  error.detail = msg
  if (targetUrl) error.targetUrl = targetUrl
  return error
}

/**
 * Valideert of een string een geldige SoundCloud track- of playlist-URL is.
 */
export function isSoundCloudUrl(url) {
  if (!url || typeof url !== 'string') return false
  const trimmed = url.trim()
  try {
    const parsed = new URL(
      trimmed.startsWith('http://') || trimmed.startsWith('https://')
        ? trimmed
        : `https://${trimmed}`
    )
    const host = parsed.hostname.toLowerCase()
    return (
      host === 'soundcloud.com' ||
      host.endsWith('.soundcloud.com')
    ) && parsed.pathname.length > 1
  } catch {
    return false
  }
}

/**
 * Formatteert milliseconden naar een leesbare mm:ss string.
 */
export function formatDuration(ms) {
  if (!ms || typeof ms !== 'number') return '0:00'
  const totalSec = Math.floor(ms / 1000)
  const min = Math.floor(totalSec / 60)
  const sec = String(totalSec % 60).padStart(2, '0')
  return `${min}:${sec}`
}

/**
 * Haalt metadata op van een SoundCloud-track of playlist via Rust.
 */
export async function getTrackInfo(url) {
  const targetUrl = url.trim()
  try {
    return await invoke('get_track_info', { url: targetUrl })
  } catch (err) {
    throw buildTauriError(err, 'Kan track niet ophalen.', targetUrl)
  }
}

/**
 * Zoekt tracks op SoundCloud op basis van een zoekopdracht via Rust.
 */
export async function searchSoundCloud(query, limit = 8) {
  const cleanQuery = query.trim()
  if (!cleanQuery) return []

  try {
    const results = await invoke('search_tracks', { query: cleanQuery, limit })
    return Array.isArray(results) ? results : []
  } catch (err) {
    throw buildTauriError(err, 'Kan zoekresultaten niet ophalen.')
  }
}

/**
 * Genereert de custom Tauri URI-protocol URL voor directe weergave in <audio>.
 * Op Windows (WebView2) wordt het custom protocol `scpreview` gemapt op `http://scpreview.localhost`.
 */
export function getPreviewAudioUrl(trackUrl, formatId = '') {
  if (!trackUrl || !trackUrl.trim()) return ''
  let url = `http://scpreview.localhost/preview?url=${encodeURIComponent(trackUrl.trim())}`
  if (formatId) {
    url += `&format_id=${encodeURIComponent(formatId)}`
  }
  return url
}

function getDialogFiltersForExtension(filename) {
  const ext = (filename.includes('.') ? filename.split('.').pop() : 'mp3').toLowerCase()
  const labels = {
    mp3: 'MP3-audiobestand',
    m4a: 'M4A-audiobestand',
    ogg: 'OGG-audiobestand',
    wav: 'WAV-audiobestand',
    flac: 'FLAC-audiobestand',
    aiff: 'AIFF-audiobestand',
    aif: 'AIFF-audiobestand',
    zip: 'ZIP-archief',
  }
  return [
    {
      name: labels[ext] || 'Audiobestand',
      extensions: [ext],
    },
  ]
}

/**
 * Downloadt een track rechtstreeks naar schijf via Rust en stuurt live voortgang via Tauri Channel.
 */
export async function downloadTrackStream({
  trackUrl,
  formatId,
  normalize = false,
  filename = 'track.mp3',
  onProgress = () => {},
}) {
  const targetUrl = trackUrl.trim()

  const savePath = await save({
    defaultPath: filename,
    filters: getDialogFiltersForExtension(filename),
  })

  if (!savePath) {
    return { aborted: true }
  }

  const onEvent = new Channel()
  onEvent.onmessage = (prog) => {
    onProgress({
      downloaded: prog.downloaded ?? 0,
      totalBytes: prog.totalBytes ?? 0,
      percent: prog.percent ?? 0,
      text: prog.text || 'Downloaden...',
    })
  }

  try {
    await invoke('download_track', {
      url: targetUrl,
      formatId: formatId || null,
      normalize: Boolean(normalize),
      savePath,
      onProgress: onEvent,
    })
    return { success: true, method: 'picker', savePath }
  } catch (err) {
    throw buildTauriError(err, 'Download mislukt.', targetUrl)
  }
}

/**
 * Downloadt geselecteerde playlist-tracks parallel in Rust en schrijft direct een .zip naar schijf.
 */
export async function downloadPlaylistZipFile({
  suggestedFilename = 'playlist.zip',
  trackUrls,
  normalize = false,
  onProgress = () => {},
}) {
  const savePath = await save({
    defaultPath: suggestedFilename,
    filters: getDialogFiltersForExtension(suggestedFilename),
  })

  if (!savePath) {
    return { aborted: true }
  }

  const onEvent = new Channel()
  onEvent.onmessage = (prog) => {
    onProgress({
      downloaded: prog.downloaded ?? 0,
      totalBytes: prog.totalBytes ?? 0,
      percent: prog.percent ?? 0,
      text: prog.text || 'Tracks downloaden...',
    })
  }

  try {
    const count = await invoke('download_playlist_zip', {
      trackUrls,
      normalize: Boolean(normalize),
      savePath,
      onProgress: onEvent,
    })
    return { success: true, method: 'picker', count, savePath }
  } catch (err) {
    throw buildTauriError(err, 'Download van ZIP mislukt.')
  }
}
