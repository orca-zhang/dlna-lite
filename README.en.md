<h1 align="center">
  <img src="docs/assets/readme-hero.webp" width="960" alt="dlna-lite · UPnP AV / DLNA media streaming from a NAS to a TV">
</h1>

<p align="center"><strong>Play videos, music, and photos from your NAS on your TV</strong></p>
<p align="center"><a href="README.md">简体中文</a> · <strong>English</strong></p>
<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#compatibility">Media format compatibility</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#benchmarks">Benchmarks</a>
</p>

dlna-lite is a **Rust UPnP AV / DLNA media server** for NAS devices and home networks. UPnP players discover it on the LAN, browse the catalog, and stream original media files over HTTP. The server builds a SQLite index in the background, applies filesystem changes incrementally, and reuses the index on restart.

## Quick start

Install the current stable Rust toolchain. From the repository root, copy the example configuration and point `[library].roots` at existing media folders. Relative paths resolve from the configuration file. [Example configuration](dlna-lite.example.toml)

```sh
cp dlna-lite.example.toml dlna-lite.toml
# Edit [library].roots in dlna-lite.toml
cargo run --locked --release -- dlna-lite.toml
```

Connect the player and server to the same LAN. In VLC, open **Playlist → Local Network → Universal Plug'n'Play** and select `dlna-lite`. Discovery uses IPv4 SSDP on UDP 1900. Browsing and playback use the configured HTTP port, TCP 8200 by default. Set `server.advertise_ip` to an IPv4 address the player can reach if the server has multiple interfaces.

## Compatibility

On December 7, 2026, dlna-lite on Windows x64 indexed all **41 samples** from an empty catalog. Every file passed HEAD, byte-for-byte GET, and single byte-range checks using the resource URL from UPnP Browse. Windows VLC 3.0.24 decoded **36**, and Pillow or Microsoft Edge decoded the remaining **5** from those HTTP resources. The ReadyMedia (minidlna) 1.3.3 results use the same files on WSL2 Alpine 3.25. [Retest results](docs/benchmark-results.json)

| Samples | Decoded by VLC with both servers | Also decoded from dlna-lite | dlna-lite indexed / decoded (Windows) | ReadyMedia (minidlna) indexed / decoded (Alpine) |
| --- | --- | --- | ---: | ---: |
| Video (12) | MP4 (H.264, H.265, AV1), MOV, MKV, WebM, AVI, MPEG-TS, MPEG-PS, WMV, 3GP | Ogg Theora (`.ogv`) | 12 / 12 | 11 / 11 |
| Audio (13) | MP3, M4A (AAC, ALAC), ADTS AAC, FLAC, WAV, Ogg Vorbis, WMA | AIFF, Opus (`.opus`), AC-3, DTS, WavPack (`.wv`) | 13 / 13 | 8 / 8 |
| Image (16) | JPEG, progressive JPEG | PNG, APNG, GIF, animated GIF, BMP, TIFF, TGA, AVIF, HEIC, JPEG 2000, WebP, ICO, SVG, JPEG XL | 16 / 16 | 2 / 2 |
| **Total (41)** | | | **41 / 41** | **21 / 21** |

VLC decoded HEIC and verified WavPack playback and seeking. Pillow decoded WebP, ICO, JPEG XL, and JPEG 2000. Microsoft Edge rendered SVG. dlna-lite advertises WMA as `audio/x-ms-wma`, HEIC as `image/heic`, and WebM as `video/webm`. ReadyMedia (minidlna) advertised the WebM sample as `video/x-matroska`. [Per-format results](docs/benchmark-results.json)

VLC also verified dlna-lite SSDP discovery and browsing with nine common samples. The independent UPnP control point verified discovery, paging, search, HTTP ranges, cache revalidation, and event delivery. Physical TVs, set-top boxes, and NAS hardware await testing. dlna-lite follows Photos' content-first approach to media detection. [Metadata parsing](docs/IMPLEMENTATION.md#文件类型与媒体元数据--file-identification-and-metadata)

ReadyMedia (minidlna) 1.3.3 advertises DLNA profiles for JPEG, H.264/MPEG-4 Part 2, MPEG-PS/TS, WMV, 3GP, MP3, WMA, AAC, and LPCM. It also lists generic MIME types for AVI/DivX, MKV, FLV, MOV, TiVo MPEG, WAV, FLAC, and DSD. Missing commas join the final Ogg, RealMedia, RMVB, and WebM entries. Its photo scanner accepts `.jpg` and `.jpeg`. dlna-lite advertises `audio/mpeg`, `video/mp4`, `image/jpeg`, `audio/*`, `video/*`, and `image/*`, with a specific MIME type on each resource. [ReadyMedia (minidlna) declaration](https://sourceforge.net/p/minidlna/git/ci/v1_3_3/tree/upnpglobalvars.h#l84) · [ReadyMedia (minidlna) scan extensions](https://sourceforge.net/p/minidlna/git/ci/v1_3_3/tree/utils.c#l394) · [dlna-lite declaration](src/protocol.rs#L9)

## Configuration

- Set `device.name` to customize the name shown by players. Use `device.icon` to add a PNG or JPEG icon.
- The first scan and manual reconciliation run uncapped by default. Set `library.scan_files_per_second` to a positive value to cap the scan rate.
- Set `database.scan = false` to let an external application maintain SQLite's `media` table. Enable `--features postgres` to read a PostgreSQL `dlna_media` view, or inject a Rust `catalog::Catalog` adapter.
- Set `auth.admin_token_env` to enable `POST /admin/refresh` via Bearer authentication, including for changes made while the server was stopped. The token requires at least 24 printable ASCII characters without spaces. Catalog changes trigger GENA notifications and Rust observers.
- Configure `auth.media_user` and `auth.media_password_env` to require HTTP Basic authentication for media. Players need to support sending credentials. Basic and Bearer credentials travel in cleartext over HTTP.

A Go host can load the native C ABI library with purego and manage the service through an instance handle. [Build instructions and Go example](docs/IMPLEMENTATION.md#native-c-abi--purego)

## Benchmarks

### First index with default settings

On Windows x64, dlna-lite took **0.68 s** from startup until all 3,000 media files were browsable from a fresh index. This is the median of three runs with default settings and the filesystem cache retained. [Per-run results](docs/benchmark-results.json)

### Indexing, restart, and full reconciliation

On WSL2 Alpine 3.25, dlna-lite and ReadyMedia (minidlna) 1.3.3 indexed the same 3,000 media files with the filesystem cache retained and no scan cap. First-index and restart metrics are medians of three runs. Idle memory and new-file indexing are single observations. [Benchmark script](scripts/bench_minidlna.py) · [Per-run results](docs/benchmark-results.json)

[![dlna-lite and ReadyMedia (minidlna) full reconciliation on 30,000 JPEGs and eight indexing, restart, idle memory, and new-file metrics on 3,000 files](docs/assets/benchmark-readymedia.png)](docs/assets/benchmark-readymedia.png)

| Metric | dlna-lite | ReadyMedia (minidlna) |
| --- | ---: | ---: |
| Full reconciliation of 30,000 JPEGs (ms, five-run median) | **368.86** | 11,856.40 |
| Empty database to HTTP ready (ms) | **107** | 241 |
| Empty database to full index (s) | **0.411** | 2.751 |
| First-index CPU time (ms) | **370** | 2,490 |
| First-index peak sampled RSS (MiB) | **11.5** | 38.7 |
| First-index storage writes (MiB) | **0.88** | 4.23 |
| Restart with existing index to HTTP and index ready (ms) | **57** | 215 |
| Peak RSS over 35 seconds idle (MiB, single observation) | **10.4** | 20.4 |
| Index one newly added JPEG (ms, single observation) | 64 | 61 |

**Online reconciliation and symlink loop prevention**

dlna-lite can reconcile an existing index while the server is running. The table measures full reconciliation with no file changes, from the `POST /admin/refresh` request through its response for dlna-lite and from `minidlnad -r` launch through scan completion and HTTP readiness for ReadyMedia. In the offline change test, dlna-lite also detected size changes with the original modification time and modification-time changes within the same second. [Test conditions and offline change detection](docs/IMPLEMENTATION.md#全量核对--full-reconciliation)

Scans and recursive watches skip symlinks within a share. Incremental indexing also checks each parent directory in event paths, preventing links back to ancestors from causing repeat traversal or duplicate indexing. [Symlink regression check](src/catalog.rs#L597)

One dlna-lite first-index run took 5.80 s. The 3 ms gap in the added-JPEG observation is below the roughly 50 ms polling interval. [Per-run results](docs/benchmark-results.json)

### HTTP file serving

The benchmark served the same 134.5 MiB MP4 over WSL2 Alpine 3.25 loopback from ext4. For concurrent large responses, Linux can wait for socket writability within `sendfile` and send up to 128 MiB per batch. Both servers used the same eight vCPUs and cURL used a separate set. Figures are medians of nine rounds. CPU time includes server threads and child processes. [Method](docs/IMPLEMENTATION.md#http-原文件读取--http-file-serving) · [Per-run results](docs/benchmark-results.json)

[![Concurrent download throughput and CPU time per GiB for dlna-lite and ReadyMedia](docs/assets/benchmark-streaming.png)](docs/assets/benchmark-streaming.png)

| Workload | dlna-lite | ReadyMedia (minidlna) 1.3.3 |
| --- | ---: | ---: |
| Warm, four full downloads · throughput (MiB/s) | **6,782** | 5,980 |
| Warm, single full download · throughput (MiB/s) | 1,401 | **1,414** |
| Guest cache evicted, single full download · throughput (MiB/s) | **1,632** | 1,583 |
| Warm, 1 MiB ranges with four clients · throughput (MiB/s) | **417** | 326 |
| Warm, four full downloads · CPU (ms/GiB) | **112** | 226 |
| Warm, single full download · CPU (ms/GiB) | **182** | 206 |
| Guest cache evicted, single full download · CPU (ms/GiB) | 377 | **337** |
| Warm, 1 MiB ranges with four clients · CPU (ms/GiB) | **1,064** | 6,558 |

In twelve additional four-client full-download rounds, dlna-lite and ReadyMedia reached median throughputs of **5,347** and **3,803 MiB/s**. Server CPU time was **130** and **285 ms/GiB**, respectively.

### Delivery and index size

The default Linux executable is stripped with `strip --strip-unneeded` and packed with `upx -1`. On x86_64 Alpine 3.25, the default dlna-lite executable with bundled SQLite is **3.34 MiB**, or **4.15 MiB** with its shared libraries. [Packaging and measurement method](docs/IMPLEMENTATION.md#readymediaminidlna性能对照--readymedia-minidlna-benchmark)

[![Default dlna-lite executable and system SQLite comparison of packed executables, required shared libraries, and SQLite indexes](docs/assets/benchmark-footprint.png)](docs/assets/benchmark-footprint.png)

| Metric (MiB) | dlna-lite (system SQLite) | ReadyMedia (minidlna) 1.3.3 |
| --- | ---: | ---: |
| Delivered executable (strip + UPX `-1`) | 2.27 | **0.14** |
| Delivered executable plus shared libraries | **4.67** | 101.27 |
| Resolved shared libraries | **2.39** | 101.13 |
| SQLite main file | **0.83** | 4.22 |

The comparison used the same x86_64 Alpine 3.25 environment and UPX 5.3.1. Shared-library totals count each file resolved by `ldd` once and include reusable system libraries. SQLite main-file sizes are medians from three fresh indexes of the same 3,000 files, measured after shutdown. [Raw sizes and dependency list](docs/benchmark-results.json)

### Linux file-event indexing

Each workload ran seven times. The test measured time from the last completed copy to all files in the batch appearing in SQLite, with 2 ms polling. One eight-file burst took 458 ms. [Per-run results](docs/benchmark-results.json)

[![Indexing latency across three Linux file-copy workloads, including the 458.1 ms trial](docs/assets/benchmark-file-events.png)](docs/assets/benchmark-file-events.png)

| Workload | Median indexing latency (ms) |
| --- | ---: |
| Plain single-file copy | 61.9 |
| Single-file copy preserving timestamps | 62.0 |
| Eight-file burst | 62.1 |

### Large catalog in Rust and Go

On Windows x64, the Rust executable and a Go program loading the Rust library through purego used 100,000 prepopulated SQLite rows. The table gives medians of three runs per deployment. Page and class-search requests returned up to 32 entries. [Per-run results](docs/benchmark-results.json)

[![100,000-entry catalog performance for the Rust executable and Go plus purego](docs/assets/benchmark-native.png)](docs/assets/benchmark-native.png)

| Metric | Rust executable | Go + purego |
| --- | ---: | ---: |
| Startup with existing catalog (ms) | 567.63 | **509.08** |
| First sorted page (ms) | 99.52 | **71.31** |
| Subsequent pages with the same sort (median ms) | 0.57 | **0.55** |
| Title search (ms) | 34.16 | **19.60** |
| UPnP class search (ms) | 18.81 | **13.64** |
| CPU time for the full workload (ms) | 843.75 | **609.38** |
| Peak working set (MiB) | **108.38** | 110.47 |

[Integration, events, and deployment](docs/IMPLEMENTATION.md) · [Historical porting reference](docs/DLNA_RUST_PORT.md) · [MIT license](LICENSE) · [Header photo from Unsplash](https://images.unsplash.com/photo-1464822759023-fed622ff2c3b)
