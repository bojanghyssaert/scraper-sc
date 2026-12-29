//! Tauri IPC-commando's en gedeelde applicatiestatus voor de SoundCloud Downloader desktop-app.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::State;
use tokio::sync::RwLock;

use crate::soundcloud::client::SoundCloudClient;
use crate::soundcloud::downloader::{
    download_audio_bytes, download_track_to_file, download_tracks_as_zip_to_file, DownloadProgress,
};
use crate::soundcloud::error::{CommandError, SoundCloudError};
use crate::soundcloud::media::convert_m4a_to_mp3;
use crate::soundcloud::scraper::{
    get_track_info as sc_get_track_info, resolve_download_url, search_tracks as sc_search_tracks,
    ResolveResult, SearchTrackItem,
};
use crate::soundcloud::security::validate_cdn_url;

const MAX_PREVIEW_CACHE_ENTRIES: usize = 5;

/// Gedeelde status beheerd door Tauri (`app.manage(AppState::new()?)`).
pub struct AppState {
    pub client: Arc<SoundCloudClient>,
    /// In-memory cache voor audio-previews (`key -> (bytes, media_type)`) zodat scrubbing
    /// via HTTP Range-requests direct (<1ms) werkt zonder opnieuw te downloaden.
    pub preview_cache: Arc<RwLock<HashMap<String, (Vec<u8>, String)>>>,
}

impl AppState {
    pub fn new() -> Result<Self, SoundCloudError> {
        Ok(Self {
            client: Arc::new(SoundCloudClient::new()?),
            preview_cache: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Haalt preview-audio op uit cache of downloadt en converteert (bij M4A) deze éénmalig.
    pub async fn get_or_fetch_preview(
        &self,
        url: &str,
        format_id: Option<&str>,
    ) -> Result<(Vec<u8>, String), SoundCloudError> {
        let cache_key = format!("{}|{}", url.trim(), format_id.unwrap_or(""));

        if let Some(cached) = self.preview_cache.read().await.get(&cache_key).cloned() {
            return Ok(cached);
        }

        let resolved = sc_get_track_info(&self.client, url, format_id).await?;
        let info = match resolved {
            ResolveResult::Track(t) => t,
            ResolveResult::Playlist(_) => {
                return Err(SoundCloudError::api(
                    "Audio preview is alleen beschikbaar voor losse tracks.",
                ));
            }
        };

        let download_url = if let Some(ref direct) = info.direct_url {
            validate_cdn_url(direct)?
        } else {
            resolve_download_url(
                &self.client,
                &info.stream_url,
                info.track_authorization.as_deref(),
                info.stream_protocol == "direct",
            )
            .await?
        };

        let mut raw_audio = download_audio_bytes(&self.client, &download_url, |_| {}).await?;

        if info.is_m4a || info.format_id == "m4a" {
            raw_audio = convert_m4a_to_mp3(&raw_audio, false).await?;
        }

        let media_type = if info.media_type.is_empty() {
            "audio/mpeg".to_string()
        } else {
            info.media_type
        };

        let mut cache = self.preview_cache.write().await;
        if cache.len() >= MAX_PREVIEW_CACHE_ENTRIES {
            if let Some(first_key) = cache.keys().next().cloned() {
                cache.remove(&first_key);
            }
        }
        cache.insert(cache_key, (raw_audio.clone(), media_type.clone()));

        Ok((raw_audio, media_type))
    }
}

#[tauri::command]
pub async fn get_track_info(
    state: State<'_, AppState>,
    url: String,
) -> Result<ResolveResult, CommandError> {
    sc_get_track_info(&state.client, &url, None)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub async fn search_tracks(
    state: State<'_, AppState>,
    query: String,
    limit: Option<u32>,
) -> Result<Vec<SearchTrackItem>, CommandError> {
    let cleaned = query.trim();
    if cleaned.is_empty() {
        return Err(SoundCloudError::api("Zoekopdracht mag niet leeg zijn.").into());
    }
    if cleaned.chars().count() > 120 {
        return Err(
            SoundCloudError::api("Zoekopdracht mag maximaal 120 tekens bevatten.").into(),
        );
    }

    let safe_limit = limit.unwrap_or(8).clamp(1, 50);
    sc_search_tracks(&state.client, cleaned, safe_limit)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub async fn download_track(
    state: State<'_, AppState>,
    url: String,
    format_id: Option<String>,
    normalize: bool,
    save_path: String,
    on_progress: Channel<DownloadProgress>,
) -> Result<(), CommandError> {
    let _ = on_progress.send(DownloadProgress {
        downloaded: 0,
        total_bytes: 0,
        percent: 0.0,
        text: "Track-informatie ophalen...".to_string(),
    });

    let resolved = sc_get_track_info(&state.client, &url, format_id.as_deref())
        .await
        .map_err(CommandError::from)?;

    let info = match resolved {
        ResolveResult::Track(t) => t,
        ResolveResult::Playlist(_) => {
            return Err(
                SoundCloudError::api("Gebruik de ZIP-download voor afspeellijsten.").into(),
            );
        }
    };

    download_track_to_file(
        &state.client,
        &info,
        normalize,
        Path::new(&save_path),
        move |prog| {
            let _ = on_progress.send(prog);
        },
    )
    .await
    .map_err(CommandError::from)
}

#[tauri::command]
pub async fn download_playlist_zip(
    state: State<'_, AppState>,
    track_urls: Vec<String>,
    normalize: bool,
    save_path: String,
    on_progress: Channel<DownloadProgress>,
) -> Result<usize, CommandError> {
    download_tracks_as_zip_to_file(
        Arc::clone(&state.client),
        track_urls,
        normalize,
        Path::new(&save_path),
        move |prog| {
            let _ = on_progress.send(prog);
        },
    )
    .await
    .map_err(CommandError::from)
}
