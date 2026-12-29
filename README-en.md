<div align="center">

# rust_gomoku

**A strong 15×15 Gomoku engine in Rust · Freestyle & Renju · Desktop / Android / Gomocup**

[![Release](https://img.shields.io/github/v/release/chubbyk-uu/rust-gomoku)](https://github.com/chubbyk-uu/rust-gomoku/releases/latest)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202021-orange.svg)](Cargo.toml)
[![Rules](https://img.shields.io/badge/rules-Freestyle%20%26%20Renju-4c8b5c.svg)](docs/engine.md)

[简体中文](README.md) · [Latest Release](https://github.com/chubbyk-uu/rust-gomoku/releases/latest) · [Quick Start](#quick-start) · [Playing Strength](#playing-strength) · [Documentation](docs/README.md)

<br>

<img src="docs/screenshots/desktop-gui-en.png" alt="rust_gomoku desktop GUI in Renju Pro mode showing the NNUE win-rate chart and move time" width="640">

</div>

## Highlights

- **Full Freestyle & Renju support**: Enforces exact Renju forbidden-move rules, highlighting and rejecting illegal Black moves on the board.
- **Native NNUE search**: Incremental pattern and `Mix9svq` NNUE evaluation, tactical QVCF, and Lazy SMP multithreading, with AVX2 / AVX-VNNI on x86-64 and NEON (dot-product where available) on ARM64.
- **Freestyle AI Black-Win mode**: Ships with the compact `8.7 MB` `WinningBook` (`data/freestyle_black_win.book`) paired with real-time VCF/VCT for near-instant replies.
- **Cross-platform from one core**: The same Rust engine powers the desktop browser GUI, the Android ARM64 app, and the Gomocup CLI engine, with both vs-engine and local two-player modes.
- **Reproducible evaluation suite**: Includes match runners, balanced opening fixtures, rule tests, and fixed-position regressions for honest strength tracking.

## Game Modes

| Mode | Description | Assets |
|---|---|---|
| **Pro** | Native `Mix9svq` NNUE with iterative deepening at **1 s/move** by default (0.5 / 2.5 / 5 s optional), multithreading toggle, and win-rate chart. | Requires NNUE weights |
| **Casual** | Classical fixed-depth search with Beginner, Normal, Advanced, and Master presets. | No weights required |
| **AI Black-Win** | Locks **Freestyle, AI plays Black first, you play White**, using the bundled winning book + real-time VCF/VCT. | Requires winning book |

## Screenshots

### Desktop · Freestyle AI Black-Win mode

<p align="center">
  <img src="docs/screenshots/desktop-blackwin-en.png" alt="English desktop Freestyle AI Black-Win mode" width="640">
</p>

### Android

<p align="center">
  <sub>Browser captures of the packaged Android UI connected to the Rust JNI bridge on a development machine.</sub>
</p>

<table align="center">
  <tr>
    <td align="center">
      <img src="docs/screenshots/android-portrait-en.png" alt="English Android portrait preview with Renju board and win-rate chart" height="440">
    </td>
    <td align="center">
      <img src="docs/screenshots/android-difficulty-en.png" alt="English Android new-game settings with Casual, Pro, and AI Black-Win" height="440">
    </td>
  </tr>
  <tr>
    <td align="center"><sub>Portrait game & NNUE win-rate chart</sub></td>
    <td align="center"><sub>New-game settings: Casual / Pro / AI Black-Win</sub></td>
  </tr>
</table>

<details align="center">
  <summary>View Android landscape layout screenshot</summary>
  <br>
  <img src="docs/screenshots/android-landscape-en.png" alt="English Android landscape layout" width="640">
</details>

## Quick Start

### 1. Download and play

| Platform | How to start |
|---|---|
| **Windows x64** | Extract the ZIP from [Releases](https://github.com/chubbyk-uu/rust-gomoku/releases/latest) and run `gomoku_gui.exe`. Keep the bundled `nnue/` folder and `freestyle_black_win.book` beside the executable. |
| **Android ARM64** | Install the signed APK from [Releases](https://github.com/chubbyk-uu/rust-gomoku/releases/latest). Both NNUE weight sets and the Freestyle book are bundled (an AAB is also provided). |
| **Linux / Gomocup** | Build from source below and run `gomoku_gui` or `gomocup_engine`. |

> **Notes**: The UI follows the system language by default (Simplified Chinese for Chinese locales, English otherwise) and can be overridden in desktop settings or under **More** on Android. Background music is on by default with an independent toggle from move sounds; on desktop it may start after the first click or key press, and the bundled Ogg Vorbis track requires Ogg-capable browsers (Chrome, Edge, Firefox).

### 2. Build from source

Requires a Rust toolchain (Edition 2021).

```bash
cargo build --release --locked
cargo test --locked
cargo run --release --bin gomoku_gui
```

Open `http://127.0.0.1:18080`. To pass explicit asset paths:

```bash
cargo run --release --bin gomoku_gui -- \
  --nnue-dir /path/to/weights \
  --freestyle-book data/freestyle_black_win.book
```

### 3. Run the Gomocup engine

```bash
printf 'START 15\nINFO rule 4\nINFO timeout_turn 1000\nBEGIN\nEND\n' | \
  target/release/gomocup_engine --nnue-dir /path/to/weights --threads 4
```

- `INFO rule 4` selects Renju; `INFO rule 0` selects Freestyle.
- For Freestyle, add `--freestyle-book data/freestyle_black_win.book` to enable the Black-first-win book.
- Without `--nnue-dir`, Gomocup falls back to classical search.
- See the [Gomocup guide](docs/gomocup.md) for clocks, memory, fixed-depth runs, and diagnostics, and the [Android guide](docs/android-app-design.md) for app builds and signing.

## Playing Strength

All matches compare against archived Rapfi using the **same Mix9svq weights, thread counts, paired color-swapped openings, and 1 s/move**, with draws worth 0.5 points and databases/winning books disabled on both sides.

### Historical baseline (`v0.1.21` · 600 games)

| Matchup | Games | W–L–D | Score |
|---|---:|---:|---:|
| Freestyle 1T | 100 | 39–40–21 | 49.50% |
| Freestyle 4T | 100 | 43–34–23 | 54.50% |
| Renju 1T | 200 | 85–84–31 | 50.25% |
| Renju 4T | 200 | 82–80–38 | 50.50% |
| **Total** | **600** | **249–238–113** | **50.92%** |

The combined 95% interval was **49.25%–52.58%**. A repeat of the Renju 1T matchup scored **53.00%** (**51.63%** combined).

### Held-out balanced openings v2 (`fd0edae` · 1T · 200 games)

On 2026-12-18 using the new held-out balanced opening suite (50 color-swapped pairs per rule, 32 MiB TT, 1 s/move):

| Rule | W–L–D | Score & 95% interval |
|---|---:|---:|
| Freestyle 1T | 26–16–58 | **55.00%** `[48.87%, 61.13%]` |
| Renju 1T | 32–23–45 | **54.50%** `[48.12%, 60.88%]` |
| **Combined** | **58–39–103** | **54.75%** `[50.63%, 58.87%]` |

Full hardware details, move-time distributions (mean / median / P95 / max), and paired intervals are recorded in the [performance and match log](docs/perf-log.md).

## Repository Layout & Documentation

| Path | Purpose |
|---|---|
| `src/` | Core Rust engine (board, rules, classical search, `fast_engine` NNUE, winning-book solver, Gomocup, desktop GUI) |
| `android/` | Android ARM64 app (Kotlin + WebView + `rust_bridge` JNI) |
| `data/` | Bundled compact Freestyle Black-win book (`freestyle_black_win.book`) |
| `scripts/` / `tests/` | Match runner, opening builder, rule fixtures, and search regressions |
| [`docs/`](docs/README.md) | Full documentation index ([Engine](docs/engine.md), [Gomocup](docs/gomocup.md), [Renju rules](docs/renju-forbidden-design.md), [Android](docs/android-app-design.md), [Testing](docs/testing.md), [Roadmap](docs/optimization-roadmap.md)) |

## Weights

- **Freestyle** uses one shared `Mix9svq` weight file for both colors; **Renju** loads separate Black and White networks.
- Compatible with Rapfi weight formats. See the [engine guide](docs/engine.md#nnue-weights) for filenames, search order, and classical presets.

## Acknowledgments

- [Rapfi](https://github.com/dhbloo/rapfi) & [rapfi-networks](https://github.com/dhbloo/rapfi-networks): NNUE architecture, weights (CC0-1.0), and search reference.
- [SlowRenju](https://github.com/wind23/SlowRenju) & [pygomoku](https://github.com/chubbyk-uu/pygomoku): Classical search and Renju evaluation lineage.
- *"Warm Memories"* by Serjo De Lua (Keys of Moon Music): Bundled background music.

## License

This project is currently distributed under [GPL-3.0-or-later](LICENSE). Network weights are separate assets under their upstream licenses. Full third-party notices are in [THIRD-PARTY.txt](android/app/src/main/legal/THIRD-PARTY.txt).
