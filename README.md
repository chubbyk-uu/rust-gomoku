<div align="center">

# rust_gomoku

**用 Rust 编写的高棋力 15×15 五子棋引擎 · 支持自由五子棋与连珠 · 跨桌面 / Android / Gomocup**

[![Release](https://img.shields.io/github/v/release/chubbyk-uu/rust-gomoku)](https://github.com/chubbyk-uu/rust-gomoku/releases/latest)
[![License](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202021-orange.svg)](Cargo.toml)
[![Rules](https://img.shields.io/badge/rules-Freestyle%20%26%20Renju-4c8b5c.svg)](docs/engine.md)

[English](README-en.md) · [下载最新版](https://github.com/chubbyk-uu/rust-gomoku/releases/latest) · [快速开始](#快速开始) · [棋力评测](#棋力评测) · [文档目录](docs/README.md)

<br>

<img src="docs/screenshots/desktop-gui.png" alt="rust_gomoku 桌面端连珠专业模式界面，显示 NNUE 胜率估计曲线与搜索耗时" width="640">

</div>

## 核心亮点

- **双规则完整支持**：完整实现**自由五子棋（Freestyle）**与**连珠（Renju）**规则，连珠模式下自动标出并拦截黑方禁手。
- **原生 NNUE 强力搜索**：集成增量棋型与 `Mix9svq` NNUE 评估、QVCF 战术搜索与 Lazy SMP 多线程；x86-64 支持 AVX2 / AVX-VNNI，ARM64 支持 NEON 与点积加速。
- **无禁手 AI 黑先必胜模式**：内置经过独立校验的 `8.7 MB` 紧凑必胜库（`data/freestyle_black_win.book`），配合实时 VCF/VCT 毫秒级应手。
- **开箱即用的跨平台体验**：同一套 Rust 引擎驱动桌面浏览器 GUI、Android ARM64 应用与标准 Gomocup 命令行引擎，支持人机与本地双人对弈。
- **内置可复现评测工具链**：提供对局脚本、平衡开局集、规则用例和固定局面回归，便于客观标定棋力与排查问题。

## 模式一览

| 模式 | 说明 | 权重依赖 |
|---|---|---|
| **专业（Pro）** | 原生 `Mix9svq` NNUE + 迭代加深，默认**单手 1 秒**（可选 0.5 / 2.5 / 5 秒），支持多线程开关与局势胜率曲线。 | 需要 NNUE 权重 |
| **休闲（Casual）** | 经典固定深度搜索，提供入门、普通、高级、大师四档。 | 无需权重 |
| **AI 必胜（AI Black-Win）** | 锁定**自由五子棋、AI 执黑先手、玩家执白**，基于随附必胜库 + 实时 VCF/VCT 应手。 | 需要必胜库 |

## 界面预览

### 桌面端 · 自由五子棋 AI 必胜模式

<p align="center">
  <img src="docs/screenshots/desktop-blackwin.png" alt="桌面端自由五子棋 AI 必胜模式" width="640">
</p>

### Android 端

<p align="center">
  <sub>以下为发布包中 Android 界面的浏览器预览（连接开发机 Rust JNI 桥接运行）。</sub>
</p>

<table align="center">
  <tr>
    <td align="center">
      <img src="docs/screenshots/android-portrait.png" alt="Android 竖屏连珠棋盘与胜率曲线" height="440">
    </td>
    <td align="center">
      <img src="docs/screenshots/android-difficulty.png" alt="Android 新局设置：休闲、专业与 AI 必胜" height="440">
    </td>
  </tr>
  <tr>
    <td align="center"><sub>竖屏对局与 NNUE 胜率曲线</sub></td>
    <td align="center"><sub>新局设置：休闲 / 专业 / AI 必胜</sub></td>
  </tr>
</table>

<details align="center">
  <summary>展开查看 Android 横屏布局截图</summary>
  <br>
  <img src="docs/screenshots/android-landscape.png" alt="Android 横屏布局" width="640">
</details>

## 快速开始

### 1. 直接下载游玩

| 平台 | 启动方式 |
|---|---|
| **Windows x64** | 从 [Releases](https://github.com/chubbyk-uu/rust-gomoku/releases/latest) 解压发布包，运行 `gomoku_gui.exe`，浏览器会自动打开棋盘。请保留同目录下的 `nnue/` 与 `freestyle_black_win.book`。 |
| **Android ARM64** | 从 [Releases](https://github.com/chubbyk-uu/rust-gomoku/releases/latest) 安装签名 APK，已内置双规则 NNUE 权重与无禁手必胜库（同时提供用于分发的 AAB）。 |
| **Linux / Gomocup** | 按下方步骤从源码构建并运行桌面界面或 `gomocup_engine`。 |

> **使用小贴士**：界面默认跟随系统语言（中文环境为简体中文，其余为英文），可在桌面设置或 Android「更多」中切换。背景音乐默认开启，与落子音效独立开关并自动记住偏好；桌面浏览器首次播放可能需先点击或按键，内置 Ogg Vorbis 音轨需浏览器支持 Ogg（如 Chrome、Edge、Firefox）。

### 2. 从源码构建

环境要求：Rust（Edition 2021）。

```bash
cargo build --release --locked
cargo test --locked
cargo run --release --bin gomoku_gui
```

启动后访问 `http://127.0.0.1:18080`。如需指定权重或必胜库路径：

```bash
cargo run --release --bin gomoku_gui -- \
  --nnue-dir /path/to/weights \
  --freestyle-book data/freestyle_black_win.book
```

### 3. 启动 Gomocup 引擎

```bash
printf 'START 15\nINFO rule 4\nINFO timeout_turn 1000\nBEGIN\nEND\n' | \
  target/release/gomocup_engine --nnue-dir /path/to/weights --threads 4
```

- `INFO rule 4`：连珠（Renju）；`INFO rule 0`：自由五子棋（Freestyle）。
- 自由五子棋下可追加 `--freestyle-book data/freestyle_black_win.book` 启用黑先必胜库。
- 未配置 `--nnue-dir` 时自动回退到经典搜索。
- 局时、内存、固定深度与诊断参数详见 [Gomocup 协议指南](docs/gomocup.md)；Android 构建与签名详见 [Android 指南](docs/android-app-design.md)。

## 棋力评测

所有对战均与归档 Rapfi 使用**相同 Mix9svq 权重、相同线程数、同开局换色、单手 1 秒**，和棋计 0.5 分，关闭双方数据库与必胜库。

### 历史基准（`v0.1.21` · 600 局）

| 对战组 | 局数 | 胜–负–和 | 得分率 |
|---|---:|---:|---:|
| Freestyle 1T | 100 | 39–40–21 | 49.50% |
| Freestyle 4T | 100 | 43–34–23 | 54.50% |
| Renju 1T | 200 | 85–84–31 | 50.25% |
| Renju 4T | 200 | 82–80–38 | 50.50% |
| **合计** | **600** | **249–238–113** | **50.92%** |

总得分率 95% 区间为 **49.25%–52.58%**；同配置复跑 Renju 1T 得分 **53.00%**（两轮合计 **51.63%**）。

### 平衡开局盲测 v2（`fd0edae` · 1T · 200 局）

2026-12-18 使用新筛选的留出平衡开局集（每规则 50 对换色、32 MiB TT、单手 1 秒）：

| 规则 | 胜–负–和 | 得分率与 95% 区间 |
|---|---:|---:|
| Freestyle 1T | 26–16–58 | **55.00%** `[48.87%, 61.13%]` |
| Renju 1T | 32–23–45 | **54.50%** `[48.12%, 60.88%]` |
| **合计** | **58–39–103** | **54.75%** `[50.63%, 58.87%]` |

完整测试环境、单手耗时分布（平均 / 中位 / P95 / 最大）与配对分析见[性能与棋力日志](docs/perf-log.md)。

## 项目结构与文档

| 路径 | 说明 |
|---|---|
| `src/` | Rust 核心引擎（棋盘、规则、经典搜索、`fast_engine` NNUE、必胜求解器、Gomocup 与桌面 GUI） |
| `android/` | Android ARM64 应用（Kotlin + WebView + `rust_bridge` JNI） |
| `data/` | 随仓库提供的紧凑无禁手黑先必胜库 `freestyle_black_win.book` |
| `scripts/` / `tests/` | 对局脚本、开局构建、规则与搜索回归测试 |
| [`docs/`](docs/README.md) | 完整文档目录（[引擎指南](docs/engine.md)、[Gomocup](docs/gomocup.md)、[连珠禁手](docs/renju-forbidden-design.md)、[Android](docs/android-app-design.md)、[评测指南](docs/testing.md)、[路线图](docs/optimization-roadmap.md)） |

## 引擎与权重说明

- **自由五子棋**：黑白共用一套 `Mix9svq` 权重；**连珠**：黑白分别加载独立权重。
- 项目兼容 Rapfi 权重格式，具体文件名、查找顺序与经典预设详见[引擎指南](docs/engine.md#nnue-weights)。

## 致谢

- [Rapfi](https://github.com/dhbloo/rapfi) 与 [rapfi-networks](https://github.com/dhbloo/rapfi-networks)：NNUE 架构、权重（CC0-1.0）及搜索参考实现。
- [SlowRenju](https://github.com/wind23/SlowRenju) 与 [pygomoku](https://github.com/chubbyk-uu/pygomoku)：经典搜索引擎与连珠评估参考。
- *"Warm Memories"* — Serjo De Lua (Keys of Moon Music)：内置背景音乐。

## 许可证

本项目当前按 [GPL-3.0-or-later](LICENSE) 发布。网络权重属于独立资源，许可见对应上游来源；完整第三方署名与许可声明见 [THIRD-PARTY.txt](android/app/src/main/legal/THIRD-PARTY.txt)。
