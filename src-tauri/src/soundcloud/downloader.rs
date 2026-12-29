//! Audio streaming (progressive & parallelle geordende HLS), track-verwerking en ZIP-bundeling.

use futures::stream::{self, StreamExt};
use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use url::Url;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::client::SoundCloudClient;
use super::constants::{MAX_STREAM_SIZE, MAX_ZIP_TRACKS};
use super::error::SoundCloudError;
use super::media::{convert_m4a_to_mp3, embed_metadata_bytes, fetch_artwork, normalize_audio};
use super::scraper::{get_track_info, resolve_download_url, ResolveResult, TrackInfo};
use super::security::{sanitize_filename, validate_cdn_url, validate_soundcloud_url};

const HLS_CONCURRENCY: usize = 12;
const ZIP_TRACK_CONCURRENCY: usize = 6;

/// Voortgangsupdate die via Tauri `Channel` naar de Vue-frontend wordt gestuurd.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total_bytes: u64,
    pub percent: f64,
    pub text: String,
}

/// Downloadt een audiostream (progressive of HLS `.m3u8`) naar geheugen met 250 MB limiet
/// en real-time voortgangsupdates.
pub async fn download_audio_bytes<F>(
    client: &SoundCloudClient,
    download_url: &str,
    on_progress: F,
) -> Result<Vec<u8>, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    download_audio_bytes_inner(client, download_url, MAX_STREAM_SIZE, true, on_progress).await
}

async fn download_audio_bytes_inner<F>(
    client: &SoundCloudClient,
    download_url: &str,
    max_size: usize,
    enforce_cdn_validation: bool,
    on_progress: F,
) -> Result<Vec<u8>, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    let validated_url = if enforce_cdn_validation {
        validate_cdn_url(download_url)?
    } else {
        download_url.trim().to_string()
    };

    let clean_url = validated_url
        .split('?')
        .next()
        .unwrap_or(&validated_url)
        .to_lowercase();
    let is_hls = clean_url.ends_with(".m3u8")
        || clean_url.contains(".m3u8")
        || clean_url.contains("/hls");

    if is_hls {
        download_hls_stream(
            client,
            &validated_url,
            max_size,
            enforce_cdn_validation,
            on_progress,
        )
        .await
    } else {
        download_progressive_stream(client, &validated_url, max_size, on_progress).await
    }
}

async fn download_progressive_stream<F>(
    client: &SoundCloudClient,
    url: &str,
    max_size: usize,
    on_progress: F,
) -> Result<Vec<u8>, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    let resp = client
        .http()
        .get(url)
        .send()
        .await
        .map_err(|exc| SoundCloudError::api(format!("Netwerkfout tijdens streamen: {exc}")))?;

    if resp.status().as_u16() != 200 {
        return Err(SoundCloudError::api(format!(
            "Download mislukt: HTTP {}.",
            resp.status().as_u16()
        )));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    if total_bytes as usize > max_size {
        return Err(SoundCloudError::api(
            "Audiostream overschrijdt de maximale bestandsgrootte van 250 MB.",
        ));
    }

    let mut buffer = Vec::with_capacity(total_bytes.min(16 * 1024 * 1024) as usize);
    let mut byte_stream = resp.bytes_stream();

    on_progress(DownloadProgress {
        downloaded: 0,
        total_bytes,
        percent: 0.0,
        text: "Downloaden...".to_string(),
    });

    while let Some(chunk_res) = byte_stream.next().await {
        let chunk = chunk_res.map_err(|exc| {
            SoundCloudError::api(format!("Netwerkfout tijdens streamen: {exc}"))
        })?;

        if buffer.len().saturating_add(chunk.len()) > max_size {
            return Err(SoundCloudError::api(
                "Audiostream overschrijdt de maximale bestandsgrootte van 250 MB.",
            ));
        }

        buffer.extend_from_slice(&chunk);
        let downloaded = buffer.len() as u64;
        let mb = downloaded as f64 / 1_048_576.0;

        if total_bytes > 0 {
            let pct = ((downloaded as f64 / total_bytes as f64) * 90.0).min(90.0);
            let tot = total_bytes as f64 / 1_048_576.0;
            on_progress(DownloadProgress {
                downloaded,
                total_bytes,
                percent: pct,
                text: format!("{mb:.1} MB / {tot:.1} MB ({}%)", pct.round() as u32),
            });
        } else {
            on_progress(DownloadProgress {
                downloaded,
                total_bytes: 0,
                percent: 0.0,
                text: format!("{mb:.1} MB gedownload..."),
            });
        }
    }

    Ok(buffer)
}

async fn download_hls_stream<F>(
    client: &SoundCloudClient,
    playlist_url: &str,
    max_size: usize,
    enforce_cdn_validation: bool,
    on_progress: F,
) -> Result<Vec<u8>, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    static EXT_X_MAP_RE: OnceLock<Regex> = OnceLock::new();

    let m3u8_resp = client.http().get(playlist_url).send().await.map_err(|exc| {
        SoundCloudError::api(format!("Kan HLS playlist niet ophalen: {exc}"))
    })?;

    if !m3u8_resp.status().is_success() {
        return Err(SoundCloudError::api(format!(
            "Kan HLS playlist niet ophalen: HTTP {}",
            m3u8_resp.status().as_u16()
        )));
    }

    let playlist_text = m3u8_resp.text().await.map_err(|exc| {
        SoundCloudError::api(format!("Kan HLS playlist niet lezen: {exc}"))
    })?;

    let base_url = Url::parse(playlist_url).map_err(|exc| {
        SoundCloudError::api(format!("Ongeldige HLS playlist-URL: {exc}"))
    })?;

    // Controleer op #EXT-X-MAP:URI="..." (fMP4 / M4A initialisatiesegment)
    let map_re = EXT_X_MAP_RE.get_or_init(|| {
        Regex::new(r#"(?i)#EXT-X-MAP:[^\r\n]*URI=["']?([^"',\s]+)["']?"#)
            .expect("geldige EXT-X-MAP regex")
    });
    let init_url: Option<String> = map_re
        .captures(&playlist_text)
        .and_then(|c| c.get(1))
        .and_then(|m| base_url.join(m.as_str()).ok())
        .map(|u| u.to_string());

    // Verzamel alle segment-URLs in exacte playlist-volgorde
    let segment_urls: Vec<String> = playlist_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            base_url
                .join(line)
                .map(|u| u.to_string())
                .map_err(|exc| SoundCloudError::api(format!("Ongeldige HLS segment-URL: {exc}")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    if segment_urls.is_empty() {
        return Err(SoundCloudError::api(
            "Geen segmenten gevonden in HLS playlist.",
        ));
    }

    let mut buffer = Vec::new();

    // 1. Download init-segment eerst (indien aanwezig)
    if let Some(raw_init) = init_url {
        let valid_init = if enforce_cdn_validation {
            validate_cdn_url(&raw_init)?
        } else {
            raw_init
        };

        let init_resp = client.http().get(&valid_init).send().await.map_err(|exc| {
            SoundCloudError::api(format!("Netwerkfout tijdens streamen van init-segment: {exc}"))
        })?;

        if init_resp.status().as_u16() != 200 {
            return Err(SoundCloudError::api(format!(
                "Fout bij downloaden van HLS init-segment: HTTP {}",
                init_resp.status().as_u16()
            )));
        }

        let init_bytes = init_resp.bytes().await.map_err(|exc| {
            SoundCloudError::api(format!("Netwerkfout tijdens lezen van init-segment: {exc}"))
        })?;

        if buffer.len().saturating_add(init_bytes.len()) > max_size {
            return Err(SoundCloudError::api(
                "Audiostream overschrijdt de maximale bestandsgrootte van 250 MB.",
            ));
        }
        buffer.extend_from_slice(&init_bytes);
    }

    // 2. Haal alle HLS-segmenten parallel op (max 12 tegelijk), maar ontvang ze in exacte volgorde via `.buffered()`!
    let total_segments = segment_urls.len();
    let http = client.http().clone();

    let mut seg_stream = stream::iter(segment_urls)
        .map(|seg_url| {
            let http = http.clone();
            async move {
                let valid_seg = if enforce_cdn_validation {
                    validate_cdn_url(&seg_url)?
                } else {
                    seg_url
                };

                let resp = http.get(&valid_seg).send().await.map_err(|exc| {
                    SoundCloudError::api(format!("Netwerkfout tijdens streamen van segment: {exc}"))
                })?;

                if resp.status().as_u16() != 200 {
                    return Err(SoundCloudError::api(format!(
                        "Fout bij downloaden van HLS segment: HTTP {}",
                        resp.status().as_u16()
                    )));
                }

                resp.bytes().await.map_err(|exc| {
                    SoundCloudError::api(format!("Netwerkfout tijdens streamen van segment: {exc}"))
                })
            }
        })
        .buffered(HLS_CONCURRENCY);

    let mut done_segments = 0usize;
    while let Some(seg_res) = seg_stream.next().await {
        let seg_bytes = seg_res?;
        if buffer.len().saturating_add(seg_bytes.len()) > max_size {
            return Err(SoundCloudError::api(
                "Audiostream overschrijdt de maximale bestandsgrootte van 250 MB.",
            ));
        }
        buffer.extend_from_slice(&seg_bytes);
        done_segments += 1;

        let pct = ((done_segments as f64 / total_segments as f64) * 85.0).min(85.0);
        let mb = buffer.len() as f64 / 1_048_576.0;
        on_progress(DownloadProgress {
            downloaded: buffer.len() as u64,
            total_bytes: 0,
            percent: pct,
            text: format!(
                "Downloaden ({done_segments}/{total_segments} segmenten, {mb:.1} MB)..."
            ),
        });
    }

    Ok(buffer)
}

/// Downloadt, converteert/normaliseert (indien nodig) en tagt één enkele track.
/// Haalt cover-artwork parallel met de audiostream op.
pub async fn download_and_process_track<F>(
    client: &SoundCloudClient,
    info: &TrackInfo,
    normalize: bool,
    on_progress: F,
) -> Result<Vec<u8>, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    let download_url = if let Some(ref direct) = info.direct_url {
        validate_cdn_url(direct)?
    } else {
        resolve_download_url(
            client,
            &info.stream_url,
            info.track_authorization.as_deref(),
            info.stream_protocol == "direct",
        )
        .await?
    };

    // Audio en artwork gelijktijdig ophalen!
    let (audio_res, artwork_opt) = tokio::join!(
        download_audio_bytes(client, &download_url, &on_progress),
        fetch_artwork(client.http(), &info.artwork_url)
    );

    let mut raw_audio = audio_res?;

    let is_m4a = info.is_m4a || info.format_id == "m4a";
    let extension = if info.extension.is_empty() {
        ".mp3"
    } else {
        info.extension.as_str()
    };

    if is_m4a {
        on_progress(DownloadProgress {
            downloaded: raw_audio.len() as u64,
            total_bytes: raw_audio.len() as u64,
            percent: 90.0,
            text: if normalize {
                "Converteren naar MP3 & volume normaliseren...".to_string()
            } else {
                "Converteren naar MP3...".to_string()
            },
        });
        raw_audio = convert_m4a_to_mp3(&raw_audio, normalize).await?;
    } else if normalize {
        on_progress(DownloadProgress {
            downloaded: raw_audio.len() as u64,
            total_bytes: raw_audio.len() as u64,
            percent: 90.0,
            text: "Volume normaliseren (-14 LUFS)...".to_string(),
        });
        raw_audio = normalize_audio(&raw_audio, extension, None).await?;
    }

    on_progress(DownloadProgress {
        downloaded: raw_audio.len() as u64,
        total_bytes: raw_audio.len() as u64,
        percent: 96.0,
        text: "Metadata & cover-art toevoegen...".to_string(),
    });

    let final_audio = embed_metadata_bytes(
        raw_audio,
        extension,
        &info.title,
        &info.artist,
        artwork_opt.as_deref(),
    );

    Ok(final_audio)
}

/// Downloadt één track (incl. verwerking & tagging) en schrijft het resultaat direct naar `save_path`.
pub async fn download_track_to_file<F>(
    client: &SoundCloudClient,
    info: &TrackInfo,
    normalize: bool,
    save_path: &Path,
    on_progress: F,
) -> Result<(), SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync,
{
    let final_audio = download_and_process_track(client, info, normalize, &on_progress).await?;
    let total = final_audio.len() as u64;

    tokio::fs::write(save_path, &final_audio)
        .await
        .map_err(|exc| SoundCloudError::api(format!("Kon bestand niet opslaan: {exc}")))?;

    on_progress(DownloadProgress {
        downloaded: total,
        total_bytes: total,
        percent: 100.0,
        text: "Opgeslagen!".to_string(),
    });

    Ok(())
}

/// Downloadt meerdere tracks parallel (max 6 tegelijk), voorziet ze van metadata
/// en schrijft het ZIP-archief rechtstreeks naar `save_path` op schijf.
pub async fn download_tracks_as_zip_to_file<F>(
    client: Arc<SoundCloudClient>,
    track_urls: Vec<String>,
    normalize: bool,
    save_path: &Path,
    on_progress: F,
) -> Result<usize, SoundCloudError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    if track_urls.is_empty() {
        return Err(SoundCloudError::api(
            "Geen tracks opgegeven om te downloaden.",
        ));
    }

    if track_urls.len() > MAX_ZIP_TRACKS {
        return Err(SoundCloudError::api(format!(
            "Maximaal {MAX_ZIP_TRACKS} tracks per ZIP-archief toegestaan (ontvangen: {}).",
            track_urls.len()
        )));
    }

    // Valideer alle URLs vooraf tegen SSRF
    let validated_urls: Vec<String> = track_urls
        .iter()
        .map(|u| validate_soundcloud_url(u))
        .collect::<Result<Vec<_>, _>>()?;

    let total_tracks = validated_urls.len();
    let completed = Arc::new(AtomicUsize::new(0));
    let on_progress = Arc::new(on_progress);

    on_progress(DownloadProgress {
        downloaded: 0,
        total_bytes: total_tracks as u64,
        percent: 0.0,
        text: format!("0 / {total_tracks} tracks gedownload..."),
    });

    let mut indexed_results: Vec<(usize, String, Vec<u8>)> = stream::iter(
        validated_urls.into_iter().enumerate(),
    )
    .map(|(index, url)| {
        let client = Arc::clone(&client);
        let completed = Arc::clone(&completed);
        let on_progress = Arc::clone(&on_progress);

        async move {
            let result = async {
                let resolved = get_track_info(&client, &url, None).await?;
                let info = match resolved {
                    ResolveResult::Track(t) => t,
                    ResolveResult::Playlist(_) => return Ok(None),
                };
                let audio = download_and_process_track(&client, &info, normalize, |_| {}).await?;
                let filename = if info.filename.is_empty() {
                    format!("track_{}{}", index + 1, info.extension)
                } else {
                    info.filename.clone()
                };
                Ok::<Option<(usize, String, Vec<u8>)>, SoundCloudError>(Some((
                    index, filename, audio,
                )))
            }
            .await;

            let done = completed.fetch_add(1, Ordering::SeqCst) + 1;
            let pct = ((done as f64 / total_tracks as f64) * 90.0).min(90.0);
            on_progress(DownloadProgress {
                downloaded: done as u64,
                total_bytes: total_tracks as u64,
                percent: pct,
                text: format!("Track {done} / {total_tracks} gedownload..."),
            });

            match result {
                Ok(item) => item,
                Err(exc) => {
                    tracing::warn!("Track {url} overgeslagen tijdens ZIP-download: {exc}");
                    None
                }
            }
        }
    })
    .buffer_unordered(ZIP_TRACK_CONCURRENCY)
    .filter_map(|res| async move { res })
    .collect()
    .await;

    indexed_results.sort_by_key(|(idx, _, _)| *idx);

    if indexed_results.is_empty() {
        return Err(SoundCloudError::api(
            "Geen van de geselecteerde tracks kon worden gedownload.",
        ));
    }

    let count = indexed_results.len();
    on_progress(DownloadProgress {
        downloaded: count as u64,
        total_bytes: total_tracks as u64,
        percent: 95.0,
        text: "ZIP-archief wegschrijven...".to_string(),
    });

    let save_path_buf = save_path.to_path_buf();
    tokio::task::spawn_blocking(move || write_zip_entries(&save_path_buf, indexed_results))
        .await
        .map_err(|exc| SoundCloudError::api(format!("ZIP-taak mislukt: {exc}")))??;

    on_progress(DownloadProgress {
        downloaded: count as u64,
        total_bytes: total_tracks as u64,
        percent: 100.0,
        text: "Voltooid!".to_string(),
    });

    Ok(count)
}

/// Schrijft alle tracks naar een ZIP-bestand met veilige, unieke bestandsnamen (`(2)`, `(3)`, ...).
pub(crate) fn write_zip_entries(
    save_path: &Path,
    entries: Vec<(usize, String, Vec<u8>)>,
) -> Result<(), SoundCloudError> {
    let file = File::create(save_path)
        .map_err(|exc| SoundCloudError::api(format!("Kon ZIP-bestand niet aanmaken: {exc}")))?;
    let mut zip_writer = ZipWriter::new(BufWriter::new(file));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut seen_names: HashMap<String, usize> = HashMap::new();

    for (_, filename, audio_bytes) in entries {
        let base_filename = Path::new(&filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("track.mp3");

        let (base, ext) = match base_filename.rsplit_once('.') {
            Some((b, e)) => (b, format!(".{e}")),
            None => (base_filename, String::new()),
        };
        let clean_name = sanitize_filename(base, &ext);

        let entry_name = match seen_names.get_mut(&clean_name) {
            Some(counter) => {
                *counter += 1;
                let n = *counter;
                match clean_name.rsplit_once('.') {
                    Some((nb, ne)) => format!("{nb} ({n}).{ne}"),
                    None => format!("{clean_name} ({n})"),
                }
            }
            None => {
                seen_names.insert(clean_name.clone(), 1);
                clean_name
            }
        };

        zip_writer
            .start_file(&entry_name, options)
            .map_err(|exc| SoundCloudError::api(format!("Fout bij ZIP-entry: {exc}")))?;
        zip_writer
            .write_all(&audio_bytes)
            .map_err(|exc| SoundCloudError::api(format!("Fout bij schrijven ZIP-data: {exc}")))?;
    }

    zip_writer
        .finish()
        .map_err(|exc| SoundCloudError::api(format!("Kon ZIP-archief niet afronden: {exc}")))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zip::ZipArchive;

    #[tokio::test]
    async fn test_download_progressive_stream_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/audio.mp3"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"progressive_mp3_bytes".to_vec()))
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        let data = download_audio_bytes_inner(
            &client,
            &format!("{}/audio.mp3", server.uri()),
            MAX_STREAM_SIZE,
            false,
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(data, b"progressive_mp3_bytes");
    }

    #[tokio::test]
    async fn test_download_hls_parallel_ordering_and_init_segment() {
        let server = MockServer::start().await;
        let playlist_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:6
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:10.0,
seg_0.m4s
#EXTINF:10.0,
seg_1.m4s
#EXTINF:10.0,
seg_2.m4s
#EXT-X-ENDLIST
";

        Mock::given(method("GET"))
            .and(path("/playlist.m3u8"))
            .respond_with(ResponseTemplate::new(200).set_body_string(playlist_m3u8))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/init.mp4"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"[INIT]".to_vec()))
            .mount(&server)
            .await;

        // Geef seg_0 iets meer vertraging dan seg_2 om te bewijzen dat de volgorde behouden blijft!
        Mock::given(method("GET"))
            .and(path("/seg_0.m4s"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(std::time::Duration::from_millis(40))
                    .set_body_bytes(b"[SEG0]".to_vec()),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/seg_1.m4s"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"[SEG1]".to_vec()))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/seg_2.m4s"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"[SEG2]".to_vec()))
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        let data = download_audio_bytes_inner(
            &client,
            &format!("{}/playlist.m3u8", server.uri()),
            MAX_STREAM_SIZE,
            false,
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(data, b"[INIT][SEG0][SEG1][SEG2]");
    }

    #[tokio::test]
    async fn test_download_stream_enforces_max_size_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/huge.mp3"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'X'; 2048]))
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        // Test limiet met 1024 bytes max_size
        let err = download_audio_bytes_inner(
            &client,
            &format!("{}/huge.mp3", server.uri()),
            1024,
            false,
            |_| {},
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("250 MB"));
    }

    #[tokio::test]
    async fn test_download_tracks_as_zip_limits_and_validation() {
        let client = Arc::new(SoundCloudClient::new().unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("test.zip");

        // Lege lijst
        let err_empty = download_tracks_as_zip_to_file(
            Arc::clone(&client),
            vec![],
            false,
            &zip_path,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err_empty.to_string().contains("Geen tracks opgegeven"));

        // Meer dan 50 tracks
        let too_many: Vec<String> = (0..51)
            .map(|i| format!("https://soundcloud.com/artist/track-{i}"))
            .collect();
        let err_limit = download_tracks_as_zip_to_file(
            Arc::clone(&client),
            too_many,
            false,
            &zip_path,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err_limit.to_string().contains("Maximaal 50 tracks"));

        // SSRF-URL in lijst
        let ssrf_urls = vec![
            "https://soundcloud.com/artist/legit".to_string(),
            "http://127.0.0.1:8000/admin".to_string(),
        ];
        let err_ssrf = download_tracks_as_zip_to_file(
            Arc::clone(&client),
            ssrf_urls,
            false,
            &zip_path,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err_ssrf.to_string().contains("Onveilig URL-schema"));
    }

    #[test]
    fn test_write_zip_entries_duplicate_and_safe_filenames() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("playlist.zip");

        let entries = vec![
            (0, "../../Duplicate Track.mp3".to_string(), b"audio_1".to_vec()),
            (1, "../../Duplicate Track.mp3".to_string(), b"audio_2".to_vec()),
            (2, "../../Duplicate Track.mp3".to_string(), b"audio_3".to_vec()),
        ];

        write_zip_entries(&zip_path, entries).unwrap();

        let file = File::open(&zip_path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        assert_eq!(archive.len(), 3);

        let mut names = Vec::new();
        for i in 0..archive.len() {
            let mut f = archive.by_index(i).unwrap();
            let name = f.name().to_string();
            assert!(!name.contains(".."));
            assert!(!name.contains('/'));
            assert!(!name.contains('\\'));
            let mut content = Vec::new();
            f.read_to_end(&mut content).unwrap();
            names.push((name, content));
        }

        assert_eq!(names[0], ("Duplicate Track.mp3".to_string(), b"audio_1".to_vec()));
        assert_eq!(names[1], ("Duplicate Track (2).mp3".to_string(), b"audio_2".to_vec()));
        assert_eq!(names[2], ("Duplicate Track (3).mp3".to_string(), b"audio_3".to_vec()));
    }
}
