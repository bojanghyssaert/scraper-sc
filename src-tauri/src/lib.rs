pub mod commands;
pub mod soundcloud;

use commands::AppState;
use std::sync::OnceLock;
use tauri::http::{header, Response, StatusCode};
use tauri::Manager;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use url::Url;

static LOG_GUARD: OnceLock<WorkerGuard> = OnceLock::new();

fn init_logging(app: &tauri::App) {
    let log_dir = app
        .path()
        .app_log_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("logs"));
    let _ = std::fs::create_dir_all(&log_dir);

    let file_appender = tracing_appender::rolling::daily(&log_dir, "error.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let _ = LOG_GUARD.set(guard);

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(non_blocking)
        .with_ansi(false)
        .try_init();
}

/// Parseert een HTTP `Range: bytes=start-end` header naar `(start, end_inclusive)`.
fn parse_byte_range(range_header: &str, total_len: usize) -> Option<(usize, usize)> {
    if total_len == 0 {
        return None;
    }
    let spec = range_header.strip_prefix("bytes=")?;
    let first_range = spec.split(',').next()?.trim();
    let (start_str, end_str) = first_range.split_once('-')?;

    if start_str.is_empty() {
        let suffix: usize = end_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }

    let start: usize = start_str.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_str.is_empty() {
        total_len - 1
    } else {
        end_str.parse::<usize>().ok()?.min(total_len - 1)
    };

    if start <= end {
        Some((start, end))
    } else {
        None
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state = AppState::new().expect("Kon SoundCloud HTTP-client niet initialiseren");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .setup(|app| {
            init_logging(app);
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("scpreview", |ctx, request, responder| {
            let app_handle = ctx.app_handle().clone();
            let uri_str = request.uri().to_string();
            let range_header = request
                .headers()
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());

            tauri::async_runtime::spawn(async move {
                let parsed = match Url::parse(&uri_str) {
                    Ok(u) => u,
                    Err(_) => {
                        let resp = Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .body(Vec::new())
                            .unwrap();
                        responder.respond(resp);
                        return;
                    }
                };

                let mut track_url: Option<String> = None;
                let mut format_id: Option<String> = None;
                for (k, v) in parsed.query_pairs() {
                    match k.as_ref() {
                        "url" => track_url = Some(v.into_owned()),
                        "format_id" if !v.is_empty() => format_id = Some(v.into_owned()),
                        _ => {}
                    }
                }

                let Some(url) = track_url.filter(|s| !s.trim().is_empty()) else {
                    let resp = Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(b"Ontbrekende url parameter".to_vec())
                        .unwrap();
                    responder.respond(resp);
                    return;
                };

                let state = app_handle.state::<AppState>();
                match state.get_or_fetch_preview(&url, format_id.as_deref()).await {
                    Ok((audio_bytes, media_type)) => {
                        let total_len = audio_bytes.len();

                        if let Some(ref rh) = range_header {
                            if let Some((start, end)) = parse_byte_range(rh, total_len) {
                                let slice = audio_bytes[start..=end].to_vec();
                                let resp = Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(header::CONTENT_TYPE, &media_type)
                                    .header(header::ACCEPT_RANGES, "bytes")
                                    .header(
                                        header::CONTENT_RANGE,
                                        format!("bytes {start}-{end}/{total_len}"),
                                    )
                                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                                    .header(header::CACHE_CONTROL, "no-cache")
                                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                                    .body(slice)
                                    .unwrap();
                                responder.respond(resp);
                                return;
                            }
                        }

                        let resp = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, &media_type)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, total_len.to_string())
                            .header(header::CACHE_CONTROL, "no-cache")
                            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                            .body(audio_bytes)
                            .unwrap();
                        responder.respond(resp);
                    }
                    Err(exc) => {
                        let status = if exc.is_drm() {
                            StatusCode::FORBIDDEN
                        } else {
                            StatusCode::BAD_GATEWAY
                        };
                        let resp = Response::builder()
                            .status(status)
                            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                            .body(exc.to_string().into_bytes())
                            .unwrap();
                        responder.respond(resp);
                    }
                }
            });
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_track_info,
            commands::search_tracks,
            commands::download_track,
            commands::download_playlist_zip,
        ])
        .run(tauri::generate_context!())
        .expect("Fout bij het starten van de SoundCloud Downloader desktop-app");
}

#[cfg(test)]
mod tests {
    use super::parse_byte_range;

    #[test]
    fn test_parse_byte_range() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
    }
}
