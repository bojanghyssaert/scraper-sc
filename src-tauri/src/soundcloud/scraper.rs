//! SoundCloud scraping en metadata-extractie voor tracks, afspeellijsten en zoeken.

use futures::future::join_all;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use super::client::SoundCloudClient;
use super::error::SoundCloudError;
use super::security::{sanitize_filename, validate_cdn_url, validate_soundcloud_url};

/// Publieke formaatoptie voor de dropdown in de Vue-frontend.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FormatOption {
    pub id: String,
    pub label: String,
    pub extension: String,
}

/// Volledige track-metadata (publieke JSON-velden + interne streamvelden voor de downloader).
#[derive(Debug, Clone, Serialize)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub artwork_url: String,
    pub duration_ms: u64,
    pub filename: String,
    pub extension: String,
    pub media_type: String,
    pub is_artist_download: bool,
    pub is_m4a: bool,
    pub format_id: String,
    pub formats: Vec<FormatOption>,
    #[serde(skip_serializing)]
    pub stream_url: String,
    #[serde(skip_serializing)]
    pub stream_protocol: String,
    #[serde(skip_serializing)]
    pub track_authorization: Option<String>,
    #[serde(skip_serializing)]
    pub direct_url: Option<String>,
}

/// Een track-item binnen een SoundCloud playlist/album.
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistTrackItem {
    pub url: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub downloadable: bool,
    pub is_drm: bool,
}

/// Volledige playlist/album-metadata.
#[derive(Debug, Clone, Serialize)]
pub struct PlaylistInfo {
    pub title: String,
    pub artist: String,
    pub artwork_url: String,
    pub tracks: Vec<PlaylistTrackItem>,
}

/// Resultaat van `get_track_info`: óf een losse track óf een afspeellijst.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ResolveResult {
    Track(TrackInfo),
    Playlist(PlaylistInfo),
}

/// Een zoekresultaat van SoundCloud `/search/tracks`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchTrackItem {
    pub title: String,
    pub artist: String,
    pub artwork_url: String,
    pub duration_ms: u64,
    pub permalink_url: String,
    pub is_drm: bool,
}

struct InternalFormat {
    id: String,
    label: String,
    extension: String,
    media_type: String,
    stream_url: String,
    stream_protocol: String,
    direct_url: Option<String>,
    is_artist_download: bool,
    is_m4a: bool,
}

/// Wisselt een SoundCloud transcoding `stream_url` in voor de directe CDN-URL.
/// Gebruikt voor zowel transcoding-validatie als het downloaden van audio.
pub async fn resolve_download_url(
    client: &SoundCloudClient,
    stream_url: &str,
    track_authorization: Option<&str>,
    is_direct: bool,
) -> Result<String, SoundCloudError> {
    let is_api = stream_url.starts_with("https://api-v2.soundcloud.com/")
        || stream_url.starts_with(client.api_base_url());

    if is_direct || !is_api {
        return validate_cdn_url(stream_url);
    }

    let mut params: Vec<(&str, &str)> = Vec::new();
    if let Some(auth) = track_authorization {
        if !auth.is_empty() {
            params.push(("track_authorization", auth));
        }
    }

    let (resp, _) = client.fetch_with_retry(stream_url, &params, None).await?;
    let status = resp.status().as_u16();

    if status == 401 || status == 403 {
        return Err(SoundCloudError::api(format!(
            "SoundCloud API autorisatiefout ({status}) bij downloadlink: client_id ongeldig of verlopen."
        )));
    }
    if status != 200 {
        return Err(SoundCloudError::api(format!(
            "Fout bij ophalen downloadlink: HTTP {status}."
        )));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|_| SoundCloudError::api("Ongeldig antwoord bij downloadlink-aanvraag."))?;

    let download_url = data
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            SoundCloudError::api("Geen geldige downloadlocatie ontvangen van SoundCloud.")
        })?;

    validate_cdn_url(download_url)
}

fn extract_artist(item: &Value, fallback: &str) -> String {
    item.get("publisher_metadata")
        .and_then(|pm| pm.get("artist"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item.get("user")
                .and_then(|u| u.get("username"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(fallback)
        .to_string()
}

fn upgrade_artwork_url(raw: Option<&str>) -> String {
    match raw {
        Some(url) if !url.is_empty() => url.replace("-large", "-t500x500"),
        _ => String::new(),
    }
}

fn has_unencrypted_transcoding(transcodings: &[Value]) -> bool {
    transcodings.iter().any(|tc| {
        let protocol = tc
            .get("format")
            .and_then(|f| f.get("protocol"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        (protocol == "progressive" || protocol == "hls")
            && !protocol.to_lowercase().contains("encrypted")
    })
}

/// Haalt metadata op voor een SoundCloud track of afspeellijst via `/resolve`.
/// Valideert kandidaat-transcodings en playlist stub-batches volledig parallel.
pub async fn get_track_info(
    client: &SoundCloudClient,
    track_url: &str,
    format_id: Option<&str>,
) -> Result<ResolveResult, SoundCloudError> {
    let validated_url = validate_soundcloud_url(track_url)?;
    let resolve_endpoint = format!("{}/resolve", client.api_base_url());

    let (resp, _) = client
        .fetch_with_retry(&resolve_endpoint, &[("url", &validated_url)], None)
        .await?;

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(SoundCloudError::api(format!(
            "SoundCloud API autorisatiefout ({status}): client_id ongeldig of verlopen."
        )));
    }
    if status == 404 {
        return Err(SoundCloudError::api(
            "Track niet gevonden. Controleer de URL.",
        ));
    }
    if status != 200 {
        return Err(SoundCloudError::api(format!(
            "SoundCloud API gaf foutcode {status} terug."
        )));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|_| SoundCloudError::api("Ongeldig JSON-antwoord van SoundCloud."))?;

    // Afspeellijst of album
    let kind = data.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if kind == "playlist" || kind == "system-playlist" {
        return parse_playlist(client, &data).await.map(ResolveResult::Playlist);
    }

    parse_track(client, &data, format_id)
        .await
        .map(ResolveResult::Track)
}

async fn parse_playlist(
    client: &SoundCloudClient,
    data: &Value,
) -> Result<PlaylistInfo, SoundCloudError> {
    let playlist_title = data
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Onbekende afspeellijst")
        .to_string();
    let playlist_artist = extract_artist(data, "Onbekende artiest");
    let mut playlist_artwork = upgrade_artwork_url(data.get("artwork_url").and_then(|v| v.as_str()));

    let raw_tracks: Vec<&Value> = data
        .get("tracks")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|t| t.is_object()).collect())
        .unwrap_or_default();

    // Stub tracks: SoundCloud geeft na ~5 tracks vaak alleen { "id": ... } zonder title.
    // Haal alle batches van 50 IDs parallel op!
    let stub_ids: Vec<i64> = raw_tracks
        .iter()
        .filter_map(|t| {
            let has_title = t
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| !s.is_empty())
                .unwrap_or(false);
            if !has_title {
                t.get("id").and_then(|v| v.as_i64())
            } else {
                None
            }
        })
        .collect();

    let mut fetched_map: HashMap<i64, Value> = HashMap::new();
    if !stub_ids.is_empty() {
        let tracks_endpoint = format!("{}/tracks", client.api_base_url());
        let batch_futures: Vec<_> = stub_ids
            .chunks(50)
            .map(|chunk| {
                let ids_str = chunk
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let endpoint = tracks_endpoint.clone();
                async move {
                    let (resp, _) = client
                        .fetch_with_retry(&endpoint, &[("ids", &ids_str)], None)
                        .await
                        .ok()?;
                    if resp.status().as_u16() == 200 {
                        resp.json::<Vec<Value>>().await.ok()
                    } else {
                        None
                    }
                }
            })
            .collect();

        for maybe_batch in join_all(batch_futures).await {
            if let Some(batch) = maybe_batch {
                for trk in batch {
                    if let Some(id) = trk.get("id").and_then(|v| v.as_i64()) {
                        fetched_map.insert(id, trk);
                    }
                }
            }
        }
    }

    let mut parsed_tracks = Vec::with_capacity(raw_tracks.len());
    for raw in &raw_tracks {
        let has_title = raw
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);

        let item: &Value = if !has_title {
            raw.get("id")
                .and_then(|v| v.as_i64())
                .and_then(|id| fetched_map.get(&id))
                .unwrap_or(raw)
        } else {
            raw
        };

        let t_title = item
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Onbekende titel")
            .to_string();
        let t_artist = extract_artist(item, &playlist_artist);
        let t_duration = item.get("duration").and_then(|v| v.as_u64()).unwrap_or(0);
        let t_permalink = item
            .get("permalink_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let empty_vec = Vec::new();
        let t_transcodings = item
            .get("media")
            .and_then(|m| m.get("transcodings"))
            .and_then(|v| v.as_array())
            .unwrap_or(&empty_vec);

        let has_unenc = has_unencrypted_transcoding(t_transcodings);
        let is_downloadable_flag = item
            .get("downloadable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let t_is_drm = !has_unenc && !is_downloadable_flag;

        if playlist_artwork.is_empty() {
            let candidate_art = upgrade_artwork_url(item.get("artwork_url").and_then(|v| v.as_str()));
            if !candidate_art.is_empty() {
                playlist_artwork = candidate_art;
            }
        }

        parsed_tracks.push(PlaylistTrackItem {
            url: t_permalink,
            title: t_title,
            artist: t_artist,
            duration_ms: t_duration,
            downloadable: !t_is_drm,
            is_drm: t_is_drm,
        });
    }

    Ok(PlaylistInfo {
        title: playlist_title,
        artist: playlist_artist,
        artwork_url: playlist_artwork,
        tracks: parsed_tracks,
    })
}

async fn parse_track(
    client: &SoundCloudClient,
    data: &Value,
    format_id: Option<&str>,
) -> Result<TrackInfo, SoundCloudError> {
    let title = data
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Onbekende titel")
        .to_string();
    let artist = extract_artist(data, "Onbekende artiest");
    let artwork_url = upgrade_artwork_url(data.get("artwork_url").and_then(|v| v.as_str()));
    let duration_ms = data.get("duration").and_then(|v| v.as_u64()).unwrap_or(0);
    let track_id = data.get("id").and_then(|v| v.as_i64());
    let track_authorization = data
        .get("track_authorization")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let empty_vec = Vec::new();
    let transcodings = data
        .get("media")
        .and_then(|m| m.get("transcodings"))
        .and_then(|v| v.as_array())
        .unwrap_or(&empty_vec);

    let mut available_formats: Vec<InternalFormat> = Vec::new();

    // 1. Officiële artist-download
    let downloadable = data
        .get("downloadable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_downloads_left = data
        .get("has_downloads_left")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if downloadable && has_downloads_left {
        if let Some(tid) = track_id {
            let dl_api_url = format!("{}/tracks/{tid}/download", client.api_base_url());
            if let Ok((dl_resp, _)) = client.fetch_with_retry(&dl_api_url, &[], None).await {
                if dl_resp.status().as_u16() == 200 {
                    if let Ok(dl_json) = dl_resp.json::<Value>().await {
                        if let Some(direct_url) = dl_json
                            .get("redirectUri")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            let orig_ext = detect_original_extension(data, direct_url);
                            let orig_media_type = extension_to_mime(&orig_ext);
                            let ext_upper = orig_ext.trim_start_matches('.').to_uppercase();

                            available_formats.push(InternalFormat {
                                id: "original".to_string(),
                                label: format!("Origineel bestand ({ext_upper})"),
                                extension: orig_ext,
                                media_type: orig_media_type.to_string(),
                                stream_url: direct_url.to_string(),
                                stream_protocol: "direct".to_string(),
                                direct_url: Some(direct_url.to_string()),
                                is_artist_download: true,
                                is_m4a: false,
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Kandidaat-transcodings voor MP3 en M4A selecteren
    let prog_mp3 = find_transcoding(transcodings, "progressive", |m| m.contains("mpeg"));
    let hls_mp3 = find_transcoding(transcodings, "hls", |m| {
        m.contains("mpegurl") || m.contains("mpeg")
    });
    let prog_m4a = find_transcoding(transcodings, "progressive", |m| m.contains("mp4"));
    let hls_m4a = find_transcoding(transcodings, "hls", |m| m.contains("mp4"));

    // Unieke kandidaat-URLs verzamelen en parallel valideren
    let mut candidate_urls: Vec<String> = Vec::new();
    for cand in [prog_mp3, hls_mp3, prog_m4a, hls_m4a].into_iter().flatten() {
        if let Some(u) = cand.get("url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            if !candidate_urls.iter().any(|existing| existing == u) {
                candidate_urls.push(u.to_string());
            }
        }
    }

    let validation_futs = candidate_urls.into_iter().map(|stream_u| {
        let auth = track_authorization.clone();
        async move {
            match resolve_download_url(client, &stream_u, auth.as_deref(), false).await {
                Ok(cdn) if !cdn.is_empty() => Some(stream_u),
                Ok(_) => None,
                Err(exc) => {
                    tracing::warn!("Fout bij valideren van transcoding {stream_u}: {exc}");
                    None
                }
            }
        }
    });

    let valid_stream_urls: HashSet<String> = join_all(validation_futs)
        .await
        .into_iter()
        .flatten()
        .collect();

    // MP3 toevoegen (progressive heeft voorkeur op HLS)
    let chosen_mp3 = pick_valid(prog_mp3, hls_mp3, &valid_stream_urls);
    if let Some((url, protocol)) = chosen_mp3 {
        available_formats.push(InternalFormat {
            id: "mp3".to_string(),
            label: "MP3 (Standaard)".to_string(),
            extension: ".mp3".to_string(),
            media_type: "audio/mpeg".to_string(),
            stream_url: url,
            stream_protocol: protocol,
            direct_url: None,
            is_artist_download: false,
            is_m4a: false,
        });
    }

    // M4A toevoegen (progressive heeft voorkeur op HLS; wordt geconverteerd naar MP3)
    let chosen_m4a = pick_valid(prog_m4a, hls_m4a, &valid_stream_urls);
    if let Some((url, protocol)) = chosen_m4a {
        available_formats.push(InternalFormat {
            id: "m4a".to_string(),
            label: "MP3 (via M4A)".to_string(),
            extension: ".mp3".to_string(),
            media_type: "audio/mpeg".to_string(),
            stream_url: url,
            stream_protocol: protocol,
            direct_url: None,
            is_artist_download: false,
            is_m4a: true,
        });
    }

    // Foutafhandeling indien geen enkel onbeveiligd formaat beschikbaar is
    if available_formats.is_empty() {
        let format_list: Vec<String> = transcodings
            .iter()
            .filter(|t| t.is_object())
            .map(|t| {
                let proto = t
                    .get("format")
                    .and_then(|f| f.get("protocol"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("None");
                let mime = t
                    .get("format")
                    .and_then(|f| f.get("mime_type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("None");
                format!("{proto} ({mime})")
            })
            .collect();

        let has_encrypted = transcodings.iter().any(|t| {
            t.get("format")
                .and_then(|f| f.get("protocol"))
                .and_then(|v| v.as_str())
                .map(|p| p.to_lowercase().contains("encrypted"))
                .unwrap_or(false)
        });
        let has_unencrypted = has_unencrypted_transcoding(transcodings);

        if (has_encrypted && !has_unencrypted) || (transcodings.is_empty() && !downloadable) {
            return Err(SoundCloudError::drm(format!(
                "Dit nummer ('{title}') is DRM-beveiligd door SoundCloud en kan niet worden gedownload."
            )));
        }

        let formats_str = if format_list.is_empty() {
            "geen formaten gevonden".to_string()
        } else {
            format_list.join(", ")
        };
        return Err(SoundCloudError::api(format!(
            "Geen ondersteunde onbeveiligde MP3- of M4A-stream gevonden voor '{title}'. Beschikbare formaten: {formats_str}."
        )));
    }

    // Selecteer formaat
    let selected = if let Some(req_id) = format_id.filter(|s| !s.is_empty()) {
        available_formats
            .iter()
            .find(|f| f.id == req_id)
            .ok_or_else(|| {
                let available_ids = available_formats
                    .iter()
                    .map(|f| f.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                SoundCloudError::api(format!(
                    "Formaat '{req_id}' is niet beschikbaar voor deze track. Beschikbare formaten: {available_ids}."
                ))
            })?
    } else {
        &available_formats[0]
    };

    let base_candidate = if artist.is_empty() {
        title.clone()
    } else {
        format!("{artist} - {title}")
    };
    let filename = sanitize_filename(&base_candidate, &selected.extension);

    let formats: Vec<FormatOption> = available_formats
        .iter()
        .map(|f| FormatOption {
            id: f.id.clone(),
            label: f.label.clone(),
            extension: f.extension.clone(),
        })
        .collect();

    Ok(TrackInfo {
        title,
        artist,
        artwork_url,
        duration_ms,
        filename,
        extension: selected.extension.clone(),
        media_type: selected.media_type.clone(),
        is_artist_download: selected.is_artist_download,
        is_m4a: selected.is_m4a,
        format_id: selected.id.clone(),
        formats,
        stream_url: selected.stream_url.clone(),
        stream_protocol: selected.stream_protocol.clone(),
        track_authorization,
        direct_url: selected.direct_url.clone(),
    })
}

fn find_transcoding<'a, F>(
    transcodings: &'a [Value],
    expected_protocol: &str,
    mime_pred: F,
) -> Option<&'a Value>
where
    F: Fn(&str) -> bool,
{
    transcodings.iter().find(|t| {
        if !t.is_object() {
            return false;
        }
        let fmt = match t.get("format") {
            Some(f) => f,
            None => return false,
        };
        let protocol = fmt.get("protocol").and_then(|v| v.as_str()).unwrap_or("");
        let mime = fmt.get("mime_type").and_then(|v| v.as_str()).unwrap_or("");
        protocol == expected_protocol
            && !protocol.to_lowercase().contains("encrypted")
            && mime_pred(mime)
    })
}

fn pick_valid(
    primary: Option<&Value>,
    secondary: Option<&Value>,
    valid_urls: &HashSet<String>,
) -> Option<(String, String)> {
    for (cand, default_proto) in [(primary, "progressive"), (secondary, "hls")] {
        if let Some(tc) = cand {
            if let Some(url) = tc.get("url").and_then(|v| v.as_str()) {
                if valid_urls.contains(url) {
                    let proto = tc
                        .get("format")
                        .and_then(|f| f.get("protocol"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(default_proto);
                    return Some((url.to_string(), proto.to_string()));
                }
            }
        }
    }
    None
}

fn detect_original_extension(data: &Value, direct_url: &str) -> String {
    if let Some(orig) = data
        .get("original_format")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return format!(".{}", orig.trim_start_matches('.').to_lowercase());
    }

    let clean = direct_url
        .split('?')
        .next()
        .unwrap_or(direct_url)
        .to_lowercase();

    if clean.ends_with(".flac") {
        ".flac".to_string()
    } else if clean.ends_with(".wav") {
        ".wav".to_string()
    } else if clean.ends_with(".aif") || clean.ends_with(".aiff") {
        ".aiff".to_string()
    } else if clean.ends_with(".m4a") {
        ".m4a".to_string()
    } else if clean.ends_with(".ogg") {
        ".ogg".to_string()
    } else {
        ".mp3".to_string()
    }
}

fn extension_to_mime(ext: &str) -> &'static str {
    match ext {
        ".mp3" => "audio/mpeg",
        ".wav" => "audio/wav",
        ".flac" => "audio/flac",
        ".aiff" | ".aif" => "audio/aiff",
        ".m4a" => "audio/mp4",
        ".ogg" => "audio/ogg",
        _ => "audio/mpeg",
    }
}

/// Zoekt tracks op SoundCloud via de `/search/tracks` API.
pub async fn search_tracks(
    client: &SoundCloudClient,
    query: &str,
    limit: u32,
) -> Result<Vec<SearchTrackItem>, SoundCloudError> {
    let cleaned = query.trim();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }

    let search_endpoint = format!("{}/search/tracks", client.api_base_url());
    let limit_str = limit.to_string();

    let (resp, _) = client
        .fetch_with_retry(
            &search_endpoint,
            &[("q", cleaned), ("limit", &limit_str)],
            None,
        )
        .await?;

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(SoundCloudError::api(format!(
            "SoundCloud API autorisatiefout ({status}) bij zoeken: client_id ongeldig of verlopen."
        )));
    }
    if status != 200 {
        return Err(SoundCloudError::api(format!(
            "SoundCloud zoek-API gaf foutcode {status} terug."
        )));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|_| SoundCloudError::api("Ongeldig JSON-antwoord van SoundCloud zoek-API."))?;

    let mut results = Vec::new();
    if let Some(collection) = data.get("collection").and_then(|v| v.as_array()) {
        for item in collection {
            if !item.is_object() {
                continue;
            }
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Onbekende titel")
                .to_string();
            let artist = extract_artist(item, "Onbekende artiest");
            let artwork_url = upgrade_artwork_url(item.get("artwork_url").and_then(|v| v.as_str()));
            let duration_ms = item.get("duration").and_then(|v| v.as_u64()).unwrap_or(0);
            let permalink_url = item
                .get("permalink_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let downloadable = item
                .get("downloadable")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && item
                    .get("has_downloads_left")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);

            let empty_vec = Vec::new();
            let transcodings = item
                .get("media")
                .and_then(|m| m.get("transcodings"))
                .and_then(|v| v.as_array())
                .unwrap_or(&empty_vec);

            let is_drm = !has_unencrypted_transcoding(transcodings) && !downloadable;

            results.push(SearchTrackItem {
                title,
                artist,
                artwork_url,
                duration_ms,
                permalink_url,
                is_drm,
            });
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TEST_CID: &str = "cccccccccccccccccccccccccccccccc";

    async fn setup_client(server: &MockServer) -> SoundCloudClient {
        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        client.set_client_id(TEST_CID).await;
        client
    }

    #[tokio::test]
    async fn test_get_track_info_dual_formats_and_selection() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        let resolve_body = json!({
            "title": "Dual Format Track",
            "user": { "username": "Dual Artist" },
            "artwork_url": "https://i1.sndcdn.com/artworks-dual-large.jpg",
            "duration": 180000,
            "media": {
                "transcodings": [
                    {
                        "format": { "protocol": "progressive", "mime_type": "audio/mpeg" },
                        "url": format!("{}/media/prog_mp3", server.uri())
                    },
                    {
                        "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" },
                        "url": format!("{}/media/hls_m4a", server.uri())
                    },
                    {
                        "format": { "protocol": "encrypted-hls", "mime_type": "audio/mp4" },
                        "url": format!("{}/media/encrypted", server.uri())
                    }
                ]
            }
        });

        Mock::given(method("GET"))
            .and(path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(resolve_body))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/media/prog_mp3"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "url": "https://cf-media.sndcdn.com/prog.mp3" })),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/media/hls_m4a"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({
                    "url": "https://playback.media-streaming.soundcloud.cloud/playlist.m3u8"
                })),
            )
            .mount(&server)
            .await;

        // Standaardformaat: mp3
        let res = get_track_info(&client, "https://soundcloud.com/dual/track", None)
            .await
            .unwrap();
        let track = match res {
            ResolveResult::Track(t) => t,
            _ => panic!("Verwachtte Track"),
        };

        assert_eq!(track.title, "Dual Format Track");
        assert_eq!(track.artist, "Dual Artist");
        assert_eq!(
            track.artwork_url,
            "https://i1.sndcdn.com/artworks-dual-t500x500.jpg"
        );
        assert_eq!(track.format_id, "mp3");
        assert!(!track.is_m4a);
        assert_eq!(track.formats.len(), 2);
        assert_eq!(track.formats[0].id, "mp3");
        assert_eq!(track.formats[1].id, "m4a");

        // Expliciet m4a kiezen
        let res_m4a = get_track_info(&client, "https://soundcloud.com/dual/track", Some("m4a"))
            .await
            .unwrap();
        let track_m4a = match res_m4a {
            ResolveResult::Track(t) => t,
            _ => panic!("Verwachtte Track"),
        };
        assert_eq!(track_m4a.format_id, "m4a");
        assert!(track_m4a.is_m4a);
        assert_eq!(track_m4a.extension, ".mp3");
        assert_eq!(track_m4a.stream_protocol, "hls");

        // Ongeldig format_id -> fout
        let err = get_track_info(&client, "https://soundcloud.com/dual/track", Some("ogg"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Formaat 'ogg' is niet beschikbaar"));
    }

    #[tokio::test]
    async fn test_get_track_info_official_artist_download() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        let resolve_body = json!({
            "id": 99999,
            "title": "Official DL Track",
            "user": { "username": "Pro Artist" },
            "downloadable": true,
            "has_downloads_left": true,
            "original_format": "flac",
            "media": { "transcodings": [] }
        });

        Mock::given(method("GET"))
            .and(path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(resolve_body))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/tracks/99999/download"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "redirectUri": "https://sndcdn.com/download/file.flac" })),
            )
            .mount(&server)
            .await;

        let res = get_track_info(&client, "https://soundcloud.com/pro/official-dl", None)
            .await
            .unwrap();
        let track = match res {
            ResolveResult::Track(t) => t,
            _ => panic!("Verwachtte Track"),
        };
        assert!(track.is_artist_download);
        assert_eq!(track.format_id, "original");
        assert_eq!(track.extension, ".flac");
        assert_eq!(track.media_type, "audio/flac");
        assert_eq!(track.formats[0].label, "Origineel bestand (FLAC)");
    }

    #[tokio::test]
    async fn test_get_track_info_drm_error() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        let resolve_body = json!({
            "title": "DRM Track",
            "user": { "username": "Major Label" },
            "media": {
                "transcodings": [
                    {
                        "format": { "protocol": "hls_encrypted", "mime_type": "audio/mp4" },
                        "url": format!("{}/media/encrypted", server.uri())
                    }
                ]
            }
        });

        Mock::given(method("GET"))
            .and(path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(resolve_body))
            .mount(&server)
            .await;

        let err = get_track_info(&client, "https://soundcloud.com/test/drm-track", None)
            .await
            .unwrap_err();
        assert!(err.is_drm());
        assert!(err.to_string().contains("DRM-beveiligd"));
    }

    #[tokio::test]
    async fn test_get_track_info_mp3_fails_and_m4a_succeeds() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        let resolve_body = json!({
            "title": "Broken MP3 Track",
            "user": { "username": "Electro Producer" },
            "duration": 200000,
            "media": {
                "transcodings": [
                    {
                        "format": { "protocol": "progressive", "mime_type": "audio/mpeg" },
                        "url": format!("{}/media/broken_mp3", server.uri())
                    },
                    {
                        "format": { "protocol": "hls", "mime_type": "audio/mp4" },
                        "url": format!("{}/media/working_m4a", server.uri())
                    }
                ]
            }
        });

        Mock::given(method("GET"))
            .and(path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(resolve_body))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/media/broken_mp3"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/media/working_m4a"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "url": "https://cf-media.sndcdn.com/playlist.m3u8" })),
            )
            .mount(&server)
            .await;

        let res = get_track_info(&client, "https://soundcloud.com/artist/broken-mp3", None)
            .await
            .unwrap();
        let track = match res {
            ResolveResult::Track(t) => t,
            _ => panic!("Verwachtte Track"),
        };

        assert_eq!(track.formats.len(), 1);
        assert_eq!(track.format_id, "m4a");
        assert!(track.is_m4a);
        assert!(track.filename.ends_with(".mp3"));
    }

    #[tokio::test]
    async fn test_get_track_info_playlist_with_stubs() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        let playlist_body = json!({
            "kind": "playlist",
            "title": "Summer Vibes Set",
            "user": { "username": "DJ Chill" },
            "artwork_url": "https://i1.sndcdn.com/artworks-playlist-large.jpg",
            "tracks": [
                {
                    "id": 101,
                    "title": "First Full Track",
                    "user": { "username": "DJ Chill" },
                    "permalink_url": "https://soundcloud.com/dj-chill/first-track",
                    "duration": 180000,
                    "downloadable": false,
                    "media": {
                        "transcodings": [
                            {
                                "format": { "protocol": "progressive", "mime_type": "audio/mpeg" },
                                "url": "https://api-v2.soundcloud.com/media/prog1"
                            }
                        ]
                    }
                },
                {
                    "id": 202
                }
            ]
        });

        let stub_batch_body = json!([
            {
                "id": 202,
                "title": "Second Resolved Track",
                "user": { "username": "Guest Producer" },
                "permalink_url": "https://soundcloud.com/guest/second-track",
                "duration": 210000,
                "downloadable": true,
                "has_downloads_left": true,
                "media": { "transcodings": [] }
            }
        ]);

        Mock::given(method("GET"))
            .and(path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(playlist_body))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/tracks"))
            .and(query_param("ids", "202"))
            .respond_with(ResponseTemplate::new(200).set_body_json(stub_batch_body))
            .mount(&server)
            .await;

        let res = get_track_info(
            &client,
            "https://soundcloud.com/dj-chill/sets/summer-vibes",
            None,
        )
        .await
        .unwrap();

        let pl = match res {
            ResolveResult::Playlist(p) => p,
            _ => panic!("Verwachtte Playlist"),
        };

        assert_eq!(pl.title, "Summer Vibes Set");
        assert_eq!(pl.artist, "DJ Chill");
        assert_eq!(
            pl.artwork_url,
            "https://i1.sndcdn.com/artworks-playlist-t500x500.jpg"
        );
        assert_eq!(pl.tracks.len(), 2);
        assert_eq!(pl.tracks[0].title, "First Full Track");
        assert!(!pl.tracks[0].is_drm);
        assert_eq!(pl.tracks[1].title, "Second Resolved Track");
        assert_eq!(pl.tracks[1].artist, "Guest Producer");
        assert!(!pl.tracks[1].is_drm);
    }

    #[tokio::test]
    async fn test_search_tracks_drm_and_null_handling() {
        let server = MockServer::start().await;
        let client = setup_client(&server).await;

        // Lege query doet geen netwerkverzoek
        assert!(search_tracks(&client, "   ", 8).await.unwrap().is_empty());

        let search_body = json!({
            "collection": [
                {
                    "id": 101,
                    "title": "Unencrypted Track",
                    "user": { "username": "Artist One" },
                    "artwork_url": "https://i1.sndcdn.com/artworks-large.jpg",
                    "duration": 180000,
                    "permalink_url": "https://soundcloud.com/artist-one/unencrypted",
                    "downloadable": false,
                    "media": {
                        "transcodings": [
                            { "format": { "protocol": "progressive", "mime_type": "audio/mpeg" } }
                        ]
                    }
                },
                {
                    "id": 102,
                    "title": "Null Metadata DRM Track",
                    "publisher_metadata": null,
                    "user": null,
                    "artwork_url": null,
                    "duration": 210000,
                    "permalink_url": "https://soundcloud.com/test/null-track",
                    "downloadable": false,
                    "media": null
                }
            ]
        });

        Mock::given(method("GET"))
            .and(path("/search/tracks"))
            .and(query_param("q", "ambient"))
            .and(query_param("limit", "8"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_body))
            .mount(&server)
            .await;

        let results = search_tracks(&client, "ambient", 8).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Unencrypted Track");
        assert_eq!(
            results[0].artwork_url,
            "https://i1.sndcdn.com/artworks-t500x500.jpg"
        );
        assert!(!results[0].is_drm);

        assert_eq!(results[1].artist, "Onbekende artiest");
        assert!(results[1].is_drm);
    }
}
