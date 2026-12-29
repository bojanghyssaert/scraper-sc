# 🎵 SoundCloud Downloader — Desktop App (Tauri v2 + Rust + Vue 3)

Een razendsnelle, zelfstandige Windows desktop-applicatie om SoundCloud-tracks en afspeellijsten te doorzoeken, vooraf te beluisteren en direct op te slaan. Volledig aangedreven door een **async Rust-backend (Tokio + Reqwest + Lofty)** en een **Vue 3 + Vite-frontend** in een donker SoundCloud-thema (`#181818` / `#FF5500`) — zonder Python of Docker.

---

## ✨ Functionaliteiten

* **🔍 Zoeken & Directe URL-invoer:** Zoek op artiest of titel, of plak direct een SoundCloud track- of playlist-URL.
* **🎧 Ingebouwde Audiospeler met Directe Seeking:** Beluister tracks direct via het custom `scpreview` URI-protocol met HTTP `Range`-ondersteuning en in-memory preview-cache (`<1ms` scrubbing).
* **⚡ Razendsnelle Async Rust-engine:**
  * Gedeelde HTTP/2 connection pool (`reqwest`) en single-flight `client_id` auto-refresh.
  * Parallelle HLS-segmentdownloads (12 tegelijk, samengevoegd in exacte playlist-volgorde) en parallelle playlist-downloads (6 tracks tegelijk).
  * Gelijktijdig ophalen van audio en cover-artwork via `tokio::join!`.
* **🎚️ Optionele Volume-Normalisatie (-14 LUFS):** EBU R128 `loudnorm=I=-14:TP=-1.5:LRA=11` via gebundelde FFmpeg-sidecar (1-staps conversie+normalisatie voor M4A → MP3, behoud van lossless codecs voor WAV/FLAC/AIFF).
* **🏷️ Pure-Rust Metadata & Cover-Art Tagging (`lofty`):** Automatische ID3v2- (`.mp3`) en MP4-tags (`.m4a`) inclusief PNG/JPEG cover-art.
* **📦 Playlist Batch-Download als ZIP:** Selecteer tracks en schrijf het `.zip`-archief direct naar schijf met live per-track voortgang.
* **🛡️ SSRF- & DRM-beveiliging:** Strikte HTTPS- en CDN-domeinvalidatie, path-traversal-preventie en heldere melding bij DRM-beveiligde tracks.

---

## 🚀 Ontwikkeling & Bouwen

### Vereisten (alleen voor ontwikkeling/bouwen)
* **Rust** (`rustup` / `cargo` / `rustc`) + **Visual Studio C++ Build Tools**
* **Node.js 20+** en **npm**
* **FFmpeg** (lokaal op `PATH` voor `dev`, of gekopieerd naar `src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe` voor de standalone installer)

### Lokaal draaien (`dev`)
```powershell
cd frontend
npm install
cd ..
$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\soundcloud-scraper-target"
.\frontend\node_modules\.bin\tauri.cmd dev
```

### Standalone Windows-installer bouwen (`NSIS`)
```powershell
$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\soundcloud-scraper-target"
.\frontend\node_modules\.bin\tauri.cmd build
```
De installer verschijnt in `%LOCALAPPDATA%\soundcloud-scraper-target\release\bundle\nsis\SoundCloud Downloader_1.0.0_x64-setup.exe` en maakt automatisch snelkoppelingen aan op het bureaublad en in het Startmenu.

---

## 🧪 Geautomatiseerde Tests

### Rust Backend Tests (`cargo test`)
```powershell
$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\soundcloud-scraper-target"
cargo test --lib --manifest-path src-tauri/Cargo.toml
```
Bevat **32 unit- en `wiremock`-integratietests** voor `security`, `error`, `client`, `scraper`, `media`, `downloader` en HTTP `Range`-parsing.

### Frontend Tests (`Vitest`)
```powershell
npm --prefix frontend run test
npm --prefix frontend run build
```
Bevat **35 tests** verdeeld over 6 testbestanden (`api.test.js`, `composables.test.js`, `AudioPlayer.test.js`, `SearchPanel.test.js`, `PlaylistPanel.test.js`, `TrackCard.test.js`).

---

## 🏗️ Projectstructuur

```text
soundcloud-scraper/
├── frontend/                    # Vue 3 + Vite + Vitest UI
│   └── src/
│       ├── components/          # UI-componenten (AudioPlayer, TrackCard, PlaylistPanel, ...)
│       ├── composables/         # Reactive state (useTrack, useDownload, useSearch, useSettings)
│       ├── services/api.js      # Tauri v2 IPC (invoke, Channel, plugin-dialog)
│       └── __tests__/           # Vitest component- en API-tests
└── src-tauri/                   # Tauri v2 + Rust backend
    ├── tauri.conf.json          # Venster-, NSIS-installer- & FFmpeg-sidecarconfiguratie
    ├── capabilities/            # Tauri v2 permissies
    └── src/
        ├── main.rs              # Windows entrypoint
        ├── lib.rs               # Tauri builder, scpreview URI-protocol & logging
        ├── commands.rs          # IPC-commando's & AppState
        └── soundcloud/
            ├── constants.rs     # Limieten, headers & whitelists
            ├── error.rs         # Domeinfouten & foutmelding-opschoning
            ├── security.rs      # SSRF-, CDN- & bestandsnaamvalidatie
            ├── client.rs        # HTTP/2 client & single-flight client_id refresh
            ├── scraper.rs       # Track-, playlist- (parallelle stubs) & zoekscraper
            ├── media.rs         # Lofty ID3/MP4-tagging & async FFmpeg-verwerking
            └── downloader.rs    # Parallelle HLS/progressive streaming & ZIP-bundler
```

---

## ⚠️ Disclaimer

Deze software is uitsluitend ontwikkeld voor persoonlijke en educatieve doeleinden. De applicatie omzeilt geen DRM-beveiliging (`encrypted-hls` streams worden geblokkeerd). Gebruik de tool uitsluitend voor eigen audiomateriaal of vrij gelicentieerde downloads.
