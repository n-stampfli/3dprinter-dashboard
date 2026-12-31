# Third-party files

## In this repository
| Files | Source | Licence |
|---|---|---|
| `design/fonts/Sora-*.otf` | Sora, from the Debian package fonts-sora | SIL OFL 1.1 (`design/fonts/SORA-COPYRIGHT.txt`) |
| `design/fonts/NotoSans*.ttf`, `NotoSerifDisplay-Italic.ttf` | Noto, from the Debian package fonts-noto-core | SIL OFL 1.1 (`design/fonts/NOTO-COPYRIGHT.txt`) |

Everything else, the icons in `web/icons/` included, is part of this project (MIT).

## Used, not included
Bambu Studio or OrcaSlicer (AGPL-3.0) is started as a separate program for slicing. The firmware builds against the
Arduino ESP32 core and the Adafruit NeoPixel and BME280 libraries.

## Rust crates
Fetched from crates.io at build time and locked in `Cargo.lock`. These are the crates that go into the Linux x86-64
program or run while it is built. SQLite itself (bundled with `libsqlite3-sys`) is in the public domain.

| Crate | Version | Licence |
|---|---|---|
| adler2 | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| bitflags | 2.13.3 | MIT OR Apache-2.0 |
| block-buffer | 0.10.4 | MIT OR Apache-2.0 |
| cc | 1.16.0 | MIT OR Apache-2.0 |
| cfg-if | 1.0.5 | MIT OR Apache-2.0 |
| constant_time_eq | 0.4.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 |
| crypto-common | 0.1.7 | MIT OR Apache-2.0 |
| digest | 0.10.7 | MIT OR Apache-2.0 |
| errno | 0.3.15 | MIT OR Apache-2.0 |
| fallible-iterator | 0.3.0 | MIT/Apache-2.0 |
| fallible-streaming-iterator | 0.1.9 | MIT/Apache-2.0 |
| find-msvc-tools | 0.1.18 | MIT OR Apache-2.0 |
| foldhash | 0.1.5 | Zlib |
| generic-array | 0.14.7 | MIT |
| getrandom | 0.2.17 | MIT OR Apache-2.0 |
| hashbrown | 0.15.5 | MIT OR Apache-2.0 |
| hashlink | 0.10.0 | MIT OR Apache-2.0 |
| libc | 0.2.192 | MIT OR Apache-2.0 |
| libsqlite3-sys | 0.35.0 | MIT |
| linux-raw-sys | 0.11.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| md-5 | 0.10.6 | MIT OR Apache-2.0 |
| miniz_oxide | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| once_cell | 1.21.4 | MIT OR Apache-2.0 |
| pkg-config | 0.3.34 | MIT OR Apache-2.0 |
| ring | 0.17.14 | Apache-2.0 AND ISC |
| rusqlite | 0.37.0 | MIT |
| rustix | 1.1.2 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT |
| rustls | 0.23.49 | Apache-2.0 OR ISC OR MIT |
| rustls-pki-types | 1.16.0 | MIT OR Apache-2.0 |
| rustls-webpki | 0.103.17 | ISC |
| shlex | 2.0.1 | MIT OR Apache-2.0 |
| smallvec | 1.16.7 | MIT OR Apache-2.0 |
| subtle | 2.6.1 | BSD-3-Clause |
| typenum | 1.20.1 | MIT OR Apache-2.0 |
| tz-rs | 0.7.3 | MIT OR Apache-2.0 |
| untrusted | 0.9.0 | ISC |
| vcpkg | 0.2.15 | MIT/Apache-2.0 |
| version_check | 0.9.5 | MIT/Apache-2.0 |
| zeroize | 1.9.2 | Apache-2.0 OR MIT |
