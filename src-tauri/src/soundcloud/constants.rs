//! Constanten voor SoundCloud scraping, beveiliging en streaming.

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) \
    Chrome/120.0.0.0 Safari/537.36";

pub const TIMEOUT_SECS: u64 = 10;

/// Toegestane SoundCloud hostnamen voor SSRF-beveiliging.
pub const ALLOWED_SOUNDCLOUD_HOSTS: &[&str] = &[
    "soundcloud.com",
    "www.soundcloud.com",
    "m.soundcloud.com",
    "on.soundcloud.com",
];

/// Toegestane CDN-domeinen voor audiostream SSRF-beveiliging.
pub const ALLOWED_CDN_DOMAINS: &[&str] = &[
    "soundcloud.com",
    "sndcdn.com",
    "soundcloud.cloud",
    "akamaized.net",
    "cloudfront.net",
];

/// Gereserveerde Windows bestandsnamen ter voorkoming van path traversal / OS-fouten.
pub const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL",
    "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Maximale limieten voor resource-bescherming.
pub const MAX_STREAM_SIZE: usize = 250 * 1024 * 1024; // 250 MB
pub const MAX_ZIP_TRACKS: usize = 50;
pub const MAX_FILENAME_LENGTH: usize = 120;
