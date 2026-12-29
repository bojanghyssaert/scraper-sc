//! Beveiligings- en validatiefuncties voor SoundCloud URLs en bestandsnamen.

use regex::Regex;
use std::net::IpAddr;
use std::sync::OnceLock;
use url::{Host, Url};

use super::constants::{
    ALLOWED_CDN_DOMAINS, ALLOWED_SOUNDCLOUD_HOSTS, MAX_FILENAME_LENGTH, WINDOWS_RESERVED_NAMES,
};
use super::error::SoundCloudError;

/// Valideert of een opgegeven URL een legitieme SoundCloud-URL is via HTTPS.
/// Blokkeert onveilige schema's (zoals http:// of file://), IP-adressen, localhost
/// en vreemde domeinen (SSRF-beveiliging).
pub fn validate_soundcloud_url(raw_url: &str) -> Result<String, SoundCloudError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(SoundCloudError::api(
            "Geen geldige SoundCloud-URL opgegeven.",
        ));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|exc| SoundCloudError::api(format!("Ongeldige URL-syntaxis: {exc}")))?;

    if !parsed.scheme().eq_ignore_ascii_case("https") {
        return Err(SoundCloudError::api(format!(
            "Onveilig URL-schema '{}://'. Alleen beveiligde 'https://' SoundCloud-links zijn toegestaan.",
            parsed.scheme()
        )));
    }

    let hostname = parsed.host_str().unwrap_or("").to_lowercase();
    if hostname.is_empty() || !ALLOWED_SOUNDCLOUD_HOSTS.contains(&hostname.as_str()) {
        let mut allowed = ALLOWED_SOUNDCLOUD_HOSTS.to_vec();
        allowed.sort_unstable();
        return Err(SoundCloudError::api(format!(
            "Ongeldig SoundCloud-domein '{hostname}'. Alleen officiële SoundCloud-links zijn toegestaan ({}).",
            allowed.join(", ")
        )));
    }

    if parsed.path().trim_matches('/').is_empty() {
        return Err(SoundCloudError::api(
            "Ongeldige SoundCloud-URL: er is geen track- of playlist-pad opgegeven.",
        ));
    }

    Ok(trimmed.to_string())
}

/// Valideert of een stream- of CDN-link afkomstig is van een geautoriseerd SoundCloud CDN-domein
/// (`*.soundcloud.com`, `*.sndcdn.com`, `*.soundcloud.cloud`, `*.akamaized.net`, `*.cloudfront.net`)
/// ter voorkoming van SSRF-aanvallen via audio-streams.
pub fn validate_cdn_url(raw_url: &str) -> Result<String, SoundCloudError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(SoundCloudError::api("Ongeldige stream- of CDN-URL."));
    }

    let parsed = Url::parse(trimmed)
        .map_err(|exc| SoundCloudError::api(format!("Ongeldige stream-URL-syntaxis: {exc}")))?;

    if !parsed.scheme().eq_ignore_ascii_case("https") {
        return Err(SoundCloudError::api(format!(
            "Onveilig URL-schema '{}://' voor audiostream: behoort niet tot SoundCloud of het SoundCloud CDN. Alleen 'https://' is toegestaan.",
            parsed.scheme()
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SoundCloudError::api(
            "Inloggegevens in de stream-URL zijn niet toegestaan.",
        ));
    }

    let host = parsed
        .host()
        .ok_or_else(|| SoundCloudError::api("Geen geldig hostadres in stream-URL."))?;

    // Blokkeer IP-adressen expliciet (IPv4 en IPv6)
    match host {
        Host::Ipv4(ip) => {
            return Err(SoundCloudError::api(format!(
                "Onveilige audiostream-locatie: IP-adres '{ip}' behoort niet tot SoundCloud of het SoundCloud CDN."
            )));
        }
        Host::Ipv6(ip) => {
            return Err(SoundCloudError::api(format!(
                "Onveilige audiostream-locatie: IP-adres '{ip}' behoort niet tot SoundCloud of het SoundCloud CDN."
            )));
        }
        Host::Domain(domain_str) => {
            let hostname = domain_str.to_lowercase();
            if hostname.is_empty() {
                return Err(SoundCloudError::api(
                    "Geen geldig hostadres in stream-URL.",
                ));
            }

            if hostname == "localhost" || hostname.ends_with(".localhost") {
                return Err(SoundCloudError::api(format!(
                    "Onveilige audiostream-locatie: localhost '{hostname}' behoort niet tot SoundCloud of het SoundCloud CDN."
                )));
            }

            if hostname.parse::<IpAddr>().is_ok() {
                return Err(SoundCloudError::api(format!(
                    "Onveilige audiostream-locatie: IP-adres '{hostname}' behoort niet tot SoundCloud of het SoundCloud CDN."
                )));
            }

            let is_valid_host = ALLOWED_CDN_DOMAINS.iter().any(|domain| {
                hostname == *domain || hostname.ends_with(&format!(".{domain}"))
            });

            if !is_valid_host {
                return Err(SoundCloudError::api(format!(
                    "Onveilige audiostream-locatie: domein '{hostname}' behoort niet tot SoundCloud of het SoundCloud CDN."
                )));
            }
        }
    }

    Ok(trimmed.to_string())
}

/// Schoont een bestandsnaam grondig op tegen Path Traversal en ongeldige Windows-tekens.
///
/// - Verwijdert padscheidingstekens (`/`, `\`, `..`) en stuurtekens.
/// - Vervangt ongeldige Windows-tekens (`<>:"/\|?*`).
/// - Voorkomt gereserveerde Windows-namen (`CON`, `PRN`, `AUX`, `NUL`, `COM1-9`, `LPT1-9`).
/// - Begrenst de bestandsnaam op maximaal 120 tekens (exclusief extensie).
/// - Zorgt voor een geldige extensie en veilige fallback als de naam leeg zou raken.
pub fn sanitize_filename(name: &str, extension: &str) -> String {
    static INVALID_CHARS_RE: OnceLock<Regex> = OnceLock::new();
    static MULTI_SPACE_RE: OnceLock<Regex> = OnceLock::new();

    let invalid_re = INVALID_CHARS_RE.get_or_init(|| {
        Regex::new(r#"[<>:"/\\|?*\x00-\x1f\x7f-\x9f]"#).expect("geldige invalid-chars regex")
    });
    let multi_space_re =
        MULTI_SPACE_RE.get_or_init(|| Regex::new(r"[\s_]+").expect("geldige multi-space regex"));

    let mut raw_name = name.trim().to_string();
    if raw_name.is_empty() {
        raw_name = "track".to_string();
    }

    let mut clean_ext = if !extension.is_empty() {
        format!(".{}", extension.trim_start_matches('.').to_lowercase())
    } else {
        String::new()
    };

    if !clean_ext.is_empty() && raw_name.to_lowercase().ends_with(&clean_ext) {
        let new_len = raw_name.len().saturating_sub(clean_ext.len());
        raw_name.truncate(new_len);
    } else if clean_ext.is_empty() {
        if let Some((base, ext)) = raw_name.rsplit_once('.') {
            clean_ext = format!(".{}", ext.to_lowercase());
            raw_name = base.to_string();
        }
    }

    // Verwijder directory traversal patronen (..)
    while raw_name.contains("..") {
        raw_name = raw_name.replace("..", "");
    }

    // Vervang ongeldige Windows-tekens en padscheidingstekens door een underscore
    let replaced = invalid_re.replace_all(&raw_name, "_");

    // Vervang meervoudige spaties of underscores door een enkele spatie en strip randen
    let collapsed = multi_space_re.replace_all(&replaced, " ");
    let mut sanitized = collapsed.trim_matches(|c| c == ' ' || c == '.' || c == '_').to_string();

    // Begrens op maximaal 120 tekens (UTF-8 veilig)
    if sanitized.chars().count() > MAX_FILENAME_LENGTH {
        sanitized = sanitized
            .chars()
            .take(MAX_FILENAME_LENGTH)
            .collect::<String>()
            .trim_end_matches(|c| c == ' ' || c == '.' || c == '_')
            .to_string();
    }

    // Controleer op lege naam of gereserveerde Windows bestandsnamen
    if sanitized.is_empty() {
        sanitized = "track".to_string();
    } else if WINDOWS_RESERVED_NAMES.contains(&sanitized.to_uppercase().as_str()) {
        sanitized = format!("track_{sanitized}");
    }

    format!("{sanitized}{clean_ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_soundcloud_url_blocks_ssrf() {
        let invalid_urls = [
            "http://localhost:8000",
            "http://127.0.0.1:8000",
            "file:///C:/Windows/win.ini",
            "file:///etc/passwd",
            "https://evil.com/track",
            "http://soundcloud.com/artist/track",
            "https://not-soundcloud.com/artist/track",
            "https://soundcloud.com.attacker.com/track",
            "https://169.254.169.254/latest/meta-data",
            "ftp://soundcloud.com/track",
            "javascript:alert(1)",
            "",
            "   ",
            "https://soundcloud.com/",
        ];

        for url in invalid_urls {
            assert!(
                validate_soundcloud_url(url).is_err(),
                "Verwachtte fout voor onveilige URL: {url}"
            );
        }
    }

    #[test]
    fn test_validate_soundcloud_url_allows_legitimate() {
        let valid_urls = [
            "https://soundcloud.com/artist/track",
            "https://www.soundcloud.com/artist/track",
            "https://m.soundcloud.com/artist/track",
            "https://on.soundcloud.com/shortlink",
        ];

        for url in valid_urls {
            let res = validate_soundcloud_url(url).expect("Geldige URL moet slagen");
            assert_eq!(res, url);
        }
    }

    #[test]
    fn test_validate_cdn_url_blocks_unauthorized_domains() {
        let err = validate_cdn_url("https://evil-server.com/malicious.mp3").unwrap_err();
        assert!(err.to_string().contains("behoort niet tot SoundCloud"));

        let err = validate_cdn_url("https://169.254.169.254/meta-data").unwrap_err();
        assert!(err.to_string().contains("behoort niet tot SoundCloud"));

        let err = validate_cdn_url("https://127.0.0.1/audio.mp3").unwrap_err();
        assert!(err.to_string().contains("behoort niet tot SoundCloud"));

        let err = validate_cdn_url("https://localhost/audio.mp3").unwrap_err();
        assert!(err.to_string().contains("behoort niet tot SoundCloud"));

        let err = validate_cdn_url("http://cf-media.sndcdn.com/audio.mp3").unwrap_err();
        assert!(err.to_string().contains("Onveilig URL-schema"));

        let err = validate_cdn_url("file:///C:/Windows/win.ini").unwrap_err();
        assert!(err.to_string().contains("Onveilig URL-schema"));

        let err = validate_cdn_url("https://user:pass@cf-media.sndcdn.com/audio.mp3").unwrap_err();
        assert!(err.to_string().contains("Inloggegevens"));

        // Toegestane CDN-domeinen
        let allowed = [
            "https://cf-media.sndcdn.com/audio.mp3",
            "https://api-v2.soundcloud.com/media/stream",
            "https://playback.media-streaming.soundcloud.cloud/playlist.m3u8",
            "https://audio.akamaized.net/playlist.m3u8",
            "https://d1234.cloudfront.net/playlist.m3u8",
        ];
        for url in allowed {
            assert_eq!(validate_cdn_url(url).unwrap(), url);
        }
    }

    #[test]
    fn test_sanitize_filename_path_traversal() {
        let sanitized = sanitize_filename("../../evil", ".mp3");
        assert!(!sanitized.contains(".."));
        assert!(!sanitized.contains('/'));
        assert!(!sanitized.contains('\\'));
        assert_eq!(sanitized, "evil.mp3");

        let sanitized_win = sanitize_filename(r"..\..\windows\system32", ".mp3");
        assert!(!sanitized_win.contains(".."));
        assert!(!sanitized_win.contains('\\'));
    }

    #[test]
    fn test_sanitize_filename_reserved_windows_names() {
        for res_name in ["CON", "PRN", "AUX", "NUL", "COM1", "COM9", "LPT1", "LPT9"] {
            let sanitized = sanitize_filename(res_name, ".mp3");
            assert_eq!(sanitized, format!("track_{res_name}.mp3"));
        }
    }

    #[test]
    fn test_sanitize_filename_invalid_characters() {
        let raw = r#"Artist <Remix> : "Great / Song" | Who? *Live*"#;
        let sanitized = sanitize_filename(raw, ".mp3");
        for bad_char in ['<', '>', ':', '"', '/', '\\', '|', '?', '*'] {
            assert!(!sanitized.contains(bad_char));
        }
    }

    #[test]
    fn test_sanitize_filename_length_limit() {
        let long_name = "A".repeat(250);
        let sanitized = sanitize_filename(&long_name, ".mp3");
        let base_len = sanitized.strip_suffix(".mp3").unwrap().chars().count();
        assert_eq!(base_len, MAX_FILENAME_LENGTH);
        assert_eq!(sanitized, format!("{}.mp3", "A".repeat(120)));
    }
}
