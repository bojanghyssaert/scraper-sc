import { describe, it, expect, vi, beforeEach } from 'vitest'

vi.mock('@tauri-apps/api/core', () => {
  class MockChannel {
    constructor() {
      this.onmessage = null
    }
  }
  return {
    invoke: vi.fn(),
    Channel: MockChannel,
  }
})

vi.mock('@tauri-apps/plugin-dialog', () => ({
  save: vi.fn(),
}))

import { invoke } from '@tauri-apps/api/core'
import { save } from '@tauri-apps/plugin-dialog'
import {
  isSoundCloudUrl,
  formatDuration,
  getTrackInfo,
  searchSoundCloud,
  getPreviewAudioUrl,
  downloadTrackStream,
  downloadPlaylistZipFile,
} from '../services/api'

describe('services/api.js (Tauri v2 IPC)', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  describe('isSoundCloudUrl', () => {
    it('herkent geldige SoundCloud URLs', () => {
      expect(isSoundCloudUrl('https://soundcloud.com/artist/track')).toBe(true)
      expect(isSoundCloudUrl('http://soundcloud.com/artist/track')).toBe(true)
      expect(isSoundCloudUrl('https://m.soundcloud.com/artist/track')).toBe(true)
      expect(isSoundCloudUrl('https://on.soundcloud.com/abc123xyz')).toBe(true)
      expect(isSoundCloudUrl('soundcloud.com/artist/track')).toBe(true)
    })

    it('weigert ongeldige of vreemde URLs', () => {
      expect(isSoundCloudUrl('')).toBe(false)
      expect(isSoundCloudUrl(null)).toBe(false)
      expect(isSoundCloudUrl('https://spotify.com/track/123')).toBe(false)
      expect(isSoundCloudUrl('https://soundcloud.com/')).toBe(false)
      expect(isSoundCloudUrl('soundcloud.com')).toBe(false)
      expect(isSoundCloudUrl('willekeurige tekst')).toBe(false)
    })
  })

  describe('formatDuration', () => {
    it('formatteert milliseconden naar mm:ss', () => {
      expect(formatDuration(0)).toBe('0:00')
      expect(formatDuration(null)).toBe('0:00')
      expect(formatDuration(65000)).toBe('1:05')
      expect(formatDuration(180000)).toBe('3:00')
      expect(formatDuration(3600000)).toBe('60:00')
    })
  })

  describe('getTrackInfo', () => {
    it('haalt succesvol track metadata op via Tauri invoke', async () => {
      const mockData = {
        type: 'track',
        title: 'Test Track',
        artist: 'Test Artist',
        formats: [{ id: 'mp3', label: 'MP3 (Standaard)', extension: '.mp3' }],
      }
      invoke.mockResolvedValueOnce(mockData)

      const result = await getTrackInfo('https://soundcloud.com/artist/test-track')
      expect(result.title).toBe('Test Track')
      expect(invoke).toHaveBeenCalledWith('get_track_info', {
        url: 'https://soundcloud.com/artist/test-track',
      })
    })

    it('werpt fout op bij backend-fouten', async () => {
      invoke.mockRejectedValueOnce({
        code: 'SOUNDCLOUD_ERROR',
        status: 400,
        message: 'Track niet gevonden',
        is_drm: false,
      })

      await expect(getTrackInfo('https://soundcloud.com/artist/missing')).rejects.toThrow(
        'Track niet gevonden'
      )
    })

    it('herkent DRM-foutstatus', async () => {
      invoke.mockRejectedValueOnce({
        code: 'DRM',
        status: 403,
        message: 'DRM-beveiligd door SoundCloud',
        is_drm: true,
      })

      try {
        await getTrackInfo('https://soundcloud.com/artist/drm-track')
        expect.unreachable()
      } catch (err) {
        expect(err.isDrm).toBe(true)
        expect(err.status).toBe(403)
        expect(err.message).toContain('DRM')
      }
    })
  })

  describe('searchSoundCloud', () => {
    it('geeft een lege lijst terug bij een lege query zonder invoke', async () => {
      const results = await searchSoundCloud('')
      expect(results).toEqual([])
      expect(invoke).not.toHaveBeenCalled()
    })

    it('haalt zoekresultaten op via Tauri invoke', async () => {
      const mockResults = [{ title: 'Result 1' }, { title: 'Result 2' }]
      invoke.mockResolvedValueOnce(mockResults)

      const results = await searchSoundCloud('ODESZA', 8)
      expect(results).toHaveLength(2)
      expect(results[0].title).toBe('Result 1')
      expect(invoke).toHaveBeenCalledWith('search_tracks', { query: 'ODESZA', limit: 8 })
    })

    it('werpt een fout op bij zoekfout', async () => {
      invoke.mockRejectedValueOnce({ message: 'Zoekfout', status: 400, is_drm: false })
      await expect(searchSoundCloud('test')).rejects.toThrow('Zoekfout')
    })
  })

  describe('getPreviewAudioUrl', () => {
    it('bouwt een correcte scpreview custom-protocol URL met format_id', () => {
      const url = getPreviewAudioUrl('https://soundcloud.com/artist/track', 'm4a')
      expect(url).toContain('http://scpreview.localhost/preview?url=')
      expect(url).toContain('&format_id=m4a')
    })

    it('geeft lege string terug bij lege trackUrl', () => {
      expect(getPreviewAudioUrl('')).toBe('')
      expect(getPreviewAudioUrl(null)).toBe('')
    })
  })

  describe('downloadTrackStream', () => {
    it('retourneert aborted wanneer gebruiker het dialoogvenster annuleert', async () => {
      save.mockResolvedValueOnce(null)
      const res = await downloadTrackStream({
        trackUrl: 'https://soundcloud.com/artist/track',
        filename: 'Artist - Track.mp3',
      })
      expect(res.aborted).toBe(true)
      expect(invoke).not.toHaveBeenCalled()
    })

    it('roept download_track aan met savePath en Channel', async () => {
      save.mockResolvedValueOnce('C:\\Downloads\\Artist - Track.mp3')
      invoke.mockResolvedValueOnce(undefined)

      const res = await downloadTrackStream({
        trackUrl: 'https://soundcloud.com/artist/track',
        formatId: 'mp3',
        normalize: true,
        filename: 'Artist - Track.mp3',
      })

      expect(res.success).toBe(true)
      expect(invoke).toHaveBeenCalledWith(
        'download_track',
        expect.objectContaining({
          url: 'https://soundcloud.com/artist/track',
          formatId: 'mp3',
          normalize: true,
          savePath: 'C:\\Downloads\\Artist - Track.mp3',
        })
      )
    })
  })

  describe('downloadPlaylistZipFile', () => {
    it('roept download_playlist_zip aan met savePath en trackUrls', async () => {
      save.mockResolvedValueOnce('C:\\Downloads\\Summer Vibes.zip')
      invoke.mockResolvedValueOnce(1)

      const res = await downloadPlaylistZipFile({
        suggestedFilename: 'Summer Vibes.zip',
        trackUrls: ['https://soundcloud.com/a/1'],
        normalize: true,
      })

      expect(res.success).toBe(true)
      expect(res.count).toBe(1)
      expect(invoke).toHaveBeenCalledWith(
        'download_playlist_zip',
        expect.objectContaining({
          trackUrls: ['https://soundcloud.com/a/1'],
          normalize: true,
          savePath: 'C:\\Downloads\\Summer Vibes.zip',
        })
      )
    })
  })
})
