//! Audioverwerking, formaatconversie (FFmpeg) en metadata-tagging (lofty).

use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::id3::v2::Id3v2Tag;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, Tag, TagExt, TagType};
use reqwest::Client;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Semaphore;

use super::error::{sanitize_error_detail, SoundCloudError};

const FFMPEG_TIMEOUT_SECS: u64 = 120;
const ARTWORK_TIMEOUT_SECS: u64 = 4;

/// Semaphore voor maximaal 2 gelijktijdige FFmpeg-processen (CPU-bescherming).
fn ffmpeg_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(2))
}

/// Zoekt de FFmpeg executable: eerst een gebundelde sidecar naast de app-binary,
/// daarna fallback op `ffmpeg` via het systeem-`PATH`.
pub fn resolve_ffmpeg_path() -> Result<PathBuf, SoundCloudError> {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let candidates = [
                dir.join("ffmpeg.exe"),
                dir.join("ffmpeg-x86_64-pc-windows-msvc.exe"),
                dir.join("ffmpeg"),
            ];
            for candidate in candidates {
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    // Fallback: zoek `ffmpeg` / `ffmpeg.exe` op PATH
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            #[cfg(windows)]
            let candidate = dir.join("ffmpeg.exe");
            #[cfg(not(windows))]
            let candidate = dir.join("ffmpeg");

            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(SoundCloudError::media(
        "FFmpeg executable niet gevonden op het systeem.",
    ))
}

/// Downloadt optioneel cover-artwork met een korte timeout (4s).
/// Faalt altijd veilig (`None`) zodat een mislukte cover nooit de audiodownload blokkeert.
pub async fn fetch_artwork(http: &Client, artwork_url: &str) -> Option<Vec<u8>> {
    let trimmed = artwork_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let resp = http
        .get(trimmed)
        .timeout(Duration::from_secs(ARTWORK_TIMEOUT_SECS))
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let bytes = resp.bytes().await.ok()?;
    if bytes.is_empty() {
        None
    } else {
        Some(bytes.to_vec())
    }
}

/// Voegt metadata (titel, artiest en cover-art) toe aan gedownloade audio-bytes.
/// Ondersteunt ID3v2-tags voor `.mp3` en MP4-tags voor `.m4a`/`.mp4`.
/// Faalt veilig en geeft bij fouten of niet-ondersteunde formaten de ongewijzigde bytes terug.
pub fn embed_metadata_bytes(
    audio_bytes: Vec<u8>,
    extension: &str,
    title: &str,
    artist: &str,
    artwork_data: Option<&[u8]>,
) -> Vec<u8> {
    if audio_bytes.is_empty() {
        return audio_bytes;
    }

    let ext = if extension.is_empty() {
        ".mp3".to_string()
    } else {
        format!(".{}", extension.trim_start_matches('.').to_lowercase())
    };

    let build_picture = |data: &[u8]| -> Picture {
        let mime = if data.starts_with(b"\x89PNG") {
            MimeType::Png
        } else {
            MimeType::Jpeg
        };
        Picture::new_unchecked(
            PictureType::CoverFront,
            Some(mime),
            Some("Cover".to_string()),
            data.to_vec(),
        )
    };

    match ext.as_str() {
        ".mp3" => {
            let mut buffer = audio_bytes.clone();
            let mut cursor = Cursor::new(&mut buffer);

            let mut tag = Id3v2Tag::default();
            if !title.is_empty() {
                tag.set_title(title.to_string());
            }
            if !artist.is_empty() {
                tag.set_artist(artist.to_string());
            }
            if let Some(art) = artwork_data {
                if !art.is_empty() {
                    tag.insert_picture(build_picture(art));
                }
            }

            match tag.save_to(&mut cursor, WriteOptions::default()) {
                Ok(()) => buffer,
                Err(exc) => {
                    tracing::warn!("ID3-tagging mislukt (fail-safe): {exc}");
                    audio_bytes
                }
            }
        }
        ".m4a" | ".mp4" => {
            let mut buffer = audio_bytes.clone();
            let read_result = Probe::new(Cursor::new(&buffer))
                .guess_file_type()
                .ok()
                .and_then(|p| p.options(ParseOptions::default()).read().ok());

            let Some(mut tagged_file) = read_result else {
                return audio_bytes;
            };

            let tag = match tagged_file.primary_tag_mut() {
                Some(t) => t,
                None => {
                    tagged_file.insert_tag(Tag::new(TagType::Mp4Ilst));
                    match tagged_file.primary_tag_mut() {
                        Some(t) => t,
                        None => return audio_bytes,
                    }
                }
            };

            if !title.is_empty() {
                tag.set_title(title.to_string());
            }
            if !artist.is_empty() {
                tag.set_artist(artist.to_string());
            }
            if let Some(art) = artwork_data {
                if !art.is_empty() {
                    tag.push_picture(build_picture(art));
                }
            }

            let mut cursor = Cursor::new(&mut buffer);
            match tagged_file.save_to(&mut cursor, WriteOptions::default()) {
                Ok(()) => buffer,
                Err(exc) => {
                    tracing::warn!("MP4-tagging mislukt (fail-safe): {exc}");
                    audio_bytes
                }
            }
        }
        _ => audio_bytes,
    }
}

/// Normaliseert het volume van audio-bytes via FFmpeg met het EBU R128 loudnorm-filter
/// (`-af loudnorm=I=-14:TP=-1.5:LRA=11`).
/// Ondersteunt 1-staps M4A → MP3 + normalisatie en behoudt lossless codecs (`.wav`, `.flac`, `.aiff`).
pub async fn normalize_audio(
    audio_bytes: &[u8],
    extension: &str,
    target_extension: Option<&str>,
) -> Result<Vec<u8>, SoundCloudError> {
    if audio_bytes.is_empty() {
        return Err(SoundCloudError::media(
            "Geen audiogegevens ontvangen voor volume-normalisatie.",
        ));
    }

    let ffmpeg_exe = resolve_ffmpeg_path()?;

    let in_ext = if extension.is_empty() {
        ".mp3".to_string()
    } else {
        format!(".{}", extension.trim_start_matches('.').to_lowercase())
    };

    let out_ext = if let Some(target) = target_extension.filter(|s| !s.is_empty()) {
        format!(".{}", target.trim_start_matches('.').to_lowercase())
    } else if matches!(in_ext.as_str(), ".m4a" | ".mp4" | ".aac") {
        ".mp3".to_string()
    } else {
        in_ext.clone()
    };

    let mut codec_args: Vec<&str> = vec!["-vn", "-af", "loudnorm=I=-14:TP=-1.5:LRA=11"];
    match out_ext.as_str() {
        ".mp3" => codec_args.extend(["-acodec", "libmp3lame", "-b:a", "256k"]),
        ".flac" => codec_args.extend(["-acodec", "flac"]),
        ".wav" => codec_args.extend(["-acodec", "pcm_s16le"]),
        ".aiff" | ".aif" => codec_args.extend(["-acodec", "pcm_s16be"]),
        _ => {}
    }

    run_ffmpeg_job(
        &ffmpeg_exe,
        audio_bytes,
        &in_ext,
        &out_ext,
        &codec_args,
        "volume-normalisatie",
    )
    .await
}

/// Converteert M4A/AAC audio-bytes naar MP3 (256 kbps) via FFmpeg.
/// Bij `normalize = true` gebeurt conversie + EBU R128 normalisatie in één enkele FFmpeg-stap.
pub async fn convert_m4a_to_mp3(
    m4a_bytes: &[u8],
    normalize: bool,
) -> Result<Vec<u8>, SoundCloudError> {
    if normalize {
        return normalize_audio(m4a_bytes, ".m4a", Some(".mp3")).await;
    }

    if m4a_bytes.is_empty() {
        return Err(SoundCloudError::media(
            "Geen audiogegevens ontvangen voor M4A-naar-MP3 conversie.",
        ));
    }

    let ffmpeg_exe = resolve_ffmpeg_path()?;
    run_ffmpeg_job(
        &ffmpeg_exe,
        m4a_bytes,
        ".m4a",
        ".mp3",
        &["-vn", "-acodec", "libmp3lame", "-b:a", "256k"],
        "audioconversie naar MP3",
    )
    .await
}

async fn run_ffmpeg_job(
    ffmpeg_exe: &PathBuf,
    input_bytes: &[u8],
    in_ext: &str,
    out_ext: &str,
    extra_args: &[&str],
    label: &str,
) -> Result<Vec<u8>, SoundCloudError> {
    let _permit = ffmpeg_semaphore()
        .acquire()
        .await
        .map_err(|_| SoundCloudError::media("FFmpeg-semaphore onbeschikbaar."))?;

    let tmp_dir = tempfile::tempdir().map_err(|exc| {
        SoundCloudError::media(format!(
            "Kon tijdelijke map niet aanmaken voor {label}: {exc}"
        ))
    })?;

    let input_path = tmp_dir.path().join(format!("input{in_ext}"));
    let output_path = tmp_dir.path().join(format!("output{out_ext}"));

    tokio::fs::write(&input_path, input_bytes)
        .await
        .map_err(|exc| {
            SoundCloudError::media(format!("Kon invoerbestand niet schrijven voor {label}: {exc}"))
        })?;

    let mut cmd = Command::new(ffmpeg_exe);
    cmd.arg("-y")
        .arg("-i")
        .arg(&input_path)
        .args(extra_args)
        .arg(&output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Voorkom een knipperend zwart console-venster op Windows
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd.spawn().map_err(|exc| {
        SoundCloudError::media(format!("Kon FFmpeg niet starten voor {label}: {exc}"))
    })?;

    let output = match tokio::time::timeout(
        Duration::from_secs(FFMPEG_TIMEOUT_SECS),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(exc)) => {
            return Err(SoundCloudError::media(format!(
                "Fout bij wachten op FFmpeg tijdens {label}: {exc}"
            )));
        }
        Err(_) => {
            return Err(SoundCloudError::media(format!(
                "FFmpeg-bewerking ({label}) is verlopen na {FFMPEG_TIMEOUT_SECS} seconden."
            )));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let safe_err = sanitize_error_detail(&stderr);
        return Err(SoundCloudError::media(format!(
            "Fout tijdens {label}: {safe_err}"
        )));
    }

    if !output_path.exists() {
        return Err(SoundCloudError::media(format!(
            "FFmpeg heeft geen output{out_ext} bestand gegenereerd."
        )));
    }

    tokio::fs::read(&output_path).await.map_err(|exc| {
        SoundCloudError::media(format!(
            "Kon geconverteerd bestand niet lezen na {label}: {exc}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::file::TaggedFileExt;
    use lofty::probe::Probe;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Genereert via lokale FFmpeg een kort 0.3s audiobestand voor echte end-to-end mediatests.
    async fn generate_sine_audio(ext: &str, codec: &str) -> Vec<u8> {
        let ffmpeg = resolve_ffmpeg_path().expect("Lokale FFmpeg vereist voor mediatests");
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join(format!("sine{ext}"));

        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.3",
            "-c:a",
            codec,
        ])
        .arg(&out_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);

        let status = cmd.status().await.unwrap();
        assert!(status.success(), "FFmpeg sine-generatie mislukt voor {ext}");
        tokio::fs::read(&out_path).await.unwrap()
    }

    #[tokio::test]
    async fn test_convert_m4a_to_mp3_and_embed_id3_metadata() {
        let raw_m4a = generate_sine_audio(".m4a", "aac").await;
        assert!(!raw_m4a.is_empty());

        let mp3_bytes = convert_m4a_to_mp3(&raw_m4a, false).await.unwrap();
        assert!(!mp3_bytes.is_empty());

        let fake_png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 24]].concat();
        let tagged = embed_metadata_bytes(
            mp3_bytes,
            ".mp3",
            "Zomerbries",
            "De Artiest",
            Some(&fake_png),
        );

        let parsed = Probe::new(Cursor::new(&tagged))
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = parsed.primary_tag().expect("ID3v2 tag moet aanwezig zijn");
        assert_eq!(tag.title().as_deref(), Some("Zomerbries"));
        assert_eq!(tag.artist().as_deref(), Some("De Artiest"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].mime_type(), Some(&MimeType::Png));
        assert_eq!(tag.pictures()[0].data(), fake_png.as_slice());
    }

    #[tokio::test]
    async fn test_embed_metadata_m4a_with_jpeg_artwork() {
        let raw_m4a = generate_sine_audio(".m4a", "aac").await;
        let fake_jpg = [b"\xff\xd8\xff\xe0".as_slice(), &[0u8; 24]].concat();

        let tagged = embed_metadata_bytes(
            raw_m4a,
            ".m4a",
            "M4A Track",
            "M4A Artist",
            Some(&fake_jpg),
        );

        let parsed = Probe::new(Cursor::new(&tagged))
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = parsed.primary_tag().expect("MP4 tag moet aanwezig zijn");
        assert_eq!(tag.title().as_deref(), Some("M4A Track"));
        assert_eq!(tag.artist().as_deref(), Some("M4A Artist"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].mime_type(), Some(&MimeType::Jpeg));
    }

    #[test]
    fn test_embed_metadata_unsupported_or_corrupt_returns_original() {
        assert!(embed_metadata_bytes(vec![], ".mp3", "T", "A", None).is_empty());

        let wav = b"RIFF1234WAVEfmt ".to_vec();
        assert_eq!(
            embed_metadata_bytes(wav.clone(), ".wav", "WAV", "Art", None),
            wav
        );

        let corrupt = b"not a valid mp4 file".to_vec();
        assert_eq!(
            embed_metadata_bytes(corrupt.clone(), ".m4a", "Bad", "Art", None),
            corrupt
        );
    }

    #[tokio::test]
    async fn test_normalize_audio_single_step_m4a_to_mp3_and_lossless_wav() {
        let raw_m4a = generate_sine_audio(".m4a", "aac").await;
        let normalized_mp3 = convert_m4a_to_mp3(&raw_m4a, true).await.unwrap();
        assert!(!normalized_mp3.is_empty());

        let raw_wav = generate_sine_audio(".wav", "pcm_s16le").await;
        let normalized_wav = normalize_audio(&raw_wav, ".wav", None).await.unwrap();
        assert!(normalized_wav.starts_with(b"RIFF"));
    }

    #[tokio::test]
    async fn test_convert_and_normalize_reject_empty_input() {
        let err1 = convert_m4a_to_mp3(&[], false).await.unwrap_err();
        assert!(err1.to_string().contains("Geen audiogegevens ontvangen"));

        let err2 = normalize_audio(&[], ".mp3", None).await.unwrap_err();
        assert!(err2.to_string().contains("Geen audiogegevens ontvangen"));
    }

    #[tokio::test]
    async fn test_fetch_artwork_fails_safe_on_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/broken.jpg"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let http = Client::new();
        let art = fetch_artwork(&http, &format!("{}/broken.jpg", server.uri())).await;
        assert!(art.is_none());
    }
}
