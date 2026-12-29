//! Domein-specifieke fouttypen en foutmelding-opschoning voor SoundCloud-bewerkingen.

use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SoundCloudError {
    #[error("{0}")]
    Drm(String),

    #[error("{0}")]
    Api(String),

    #[error("{0}")]
    Media(String),
}

impl SoundCloudError {
    pub fn drm(msg: impl Into<String>) -> Self {
        let m = msg.into();
        tracing::error!("SoundCloudDRMError: {m}");
        Self::Drm(m)
    }

    pub fn api(msg: impl Into<String>) -> Self {
        let m = msg.into();
        tracing::error!("SoundCloudError: {m}");
        Self::Api(m)
    }

    pub fn media(msg: impl Into<String>) -> Self {
        let m = msg.into();
        tracing::error!("SoundCloudMediaError: {m}");
        Self::Media(m)
    }

    pub fn is_drm(&self) -> bool {
        matches!(self, Self::Drm(_))
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Drm(_) => 403,
            Self::Api(_) => 400,
            Self::Media(_) => 500,
        }
    }
}

/// Gestructureerde foutrespons voor Tauri IPC-commando's richting de Vue-frontend.
#[derive(Debug, Clone, Serialize)]
pub struct CommandError {
    pub code: String,
    pub status: u16,
    pub message: String,
    pub is_drm: bool,
}

impl From<SoundCloudError> for CommandError {
    fn from(err: SoundCloudError) -> Self {
        let is_drm = err.is_drm();
        let status = err.status_code();
        let code = if is_drm {
            "DRM".to_string()
        } else if matches!(err, SoundCloudError::Media(_)) {
            "MEDIA_ERROR".to_string()
        } else {
            "SOUNDCLOUD_ERROR".to_string()
        };
        let message = sanitize_error_detail(&err.to_string());
        Self {
            code,
            status,
            message,
            is_drm,
        }
    }
}

/// Verwijdert interne Windows-bestandspaden (bijv. `C:\...`) en stacktraces uit foutmeldingen
/// zodat deze nooit naar de frontend lekken.
pub fn sanitize_error_detail(detail: &str) -> String {
    static WIN_PATH_RE: OnceLock<Regex> = OnceLock::new();
    static TRACEBACK_RE: OnceLock<Regex> = OnceLock::new();

    let win_path_re = WIN_PATH_RE
        .get_or_init(|| Regex::new(r#"[a-zA-Z]:\\[^\s'"]+"#).expect("geldige Windows-pad regex"));
    let traceback_re = TRACEBACK_RE.get_or_init(|| {
        Regex::new(r"(?s)Traceback \(most recent call last\):.*")
            .expect("geldige traceback regex")
    });

    let cleaned = win_path_re.replace_all(detail, "[bestand]");
    let cleaned = traceback_re.replace_all(&cleaned, "");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Er is een fout opgetreden.".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_detail_sanitizer_removes_windows_paths() {
        let sensitive_msg = r"Fout opgetreden in C:\Users\Admin\SecretProject\backend\main.py regel 42: bestand C:\Windows\System32\drivers\etc\hosts niet gevonden";
        let sanitized = sanitize_error_detail(sensitive_msg);
        assert!(!sanitized.contains(r"C:\Users"));
        assert!(!sanitized.contains(r"C:\Windows"));
        assert!(sanitized.contains("[bestand]"));
    }

    #[test]
    fn test_command_error_maps_drm_correctly() {
        let err: CommandError = SoundCloudError::drm("Dit nummer is DRM-beveiligd").into();
        assert!(err.is_drm);
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "DRM");
        assert!(err.message.contains("DRM-beveiligd"));
    }
}
