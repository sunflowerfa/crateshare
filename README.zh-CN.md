<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/hero-zh-dark.svg">
    <img alt="crateshare：每个 crate 只编一次，在每个副本里恢复。在 Cargo 之上新增：共享编译单元库、以文件克隆恢复、按内容核验、构建脚本只跑一次、共享增量缓存、check 与 clippy 复用 build、并发构建只编一次、自动清理。" src=".github/readme/hero-zh-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/sunflowerfa/crateshare/releases"><img alt="Release" src="https://img.shields.io/github/v/release/sunflowerfa/crateshare?style=flat-square&color=2563eb&label=release"></a>
  <a href="#许可证"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-2563eb?style=flat-square"></a>
  <img alt="Platforms: macOS, Linux, Windows" src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-2563eb?style=flat-square">
  <img alt="Rust 1.95 or later" src="https://img.shields.io/badge/rust-1.95%2B-2563eb?style=flat-square">
  <a href="https://github.com/sunflowerfa/crateshare/actions/workflows/crateshare-tests.yml"><img alt="Tests" src="https://img.shields.io/github/actions/workflow/status/sunflowerfa/crateshare/crateshare-tests.yml?branch=main&style=flat-square&label=tests"></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <b>简体中文</b> · <a href="README.ja.md">日本語</a>
</p>

git worktree、克隆、一组编程代理各自干活的副本：用 Cargo 时，每个副本都从头编一遍，每份产物各存一份。**crateshare** 给这些副本配一个共用的编译结果库（store）。一个副本只编别的副本没用同样输入编过的部分，其余从库里恢复；恢复用的是文件克隆，不额外占硬盘（APFS、Btrfs、XFS）。项目不用改。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/stats-zh-dark.svg">
  <img alt="新副本首次构建 1.1 秒，Cargo 79.8 秒；5 个 worktree 占 7.7 GB，Cargo 43.1 GB；撤销一处改动 0.3 秒，Cargo 15.5 秒。" src=".github/readme/stats-zh-light.svg" width="100%">
</picture>

> [!NOTE]
> crateshare 是 [Cargo](https://github.com/rust-lang/cargo) 的分支（fork），独立维护。它不是 Rust 官方项目，与 Rust 项目和 Cargo 团队没有关联。它跟进 Cargo 的每个稳定版，Cargo 原有的功能和行为不变。

## 快速上手

Apple 芯片的 macOS（Linux 把 target 换成 `x86_64-unknown-linux-gnu`；Windows 包和历次版本见[发布页](https://github.com/sunflowerfa/crateshare/releases)）：

```sh
tag=v1.100.0-cs.1 target=aarch64-apple-darwin
curl -LO https://github.com/sunflowerfa/crateshare/releases/download/$tag/crateshare-$tag-$target.tar.gz
tar xzf crateshare-$tag-$target.tar.gz
crateshare-$tag-$target/cargo-crateshare install --from crateshare-$tag-$target
```

装完就生效：所有项目里的 `cargo build`、`cargo test` 等都走 crateshare，`cargo crateshare status` 显示当前用的库。`cargo crateshare uninstall` 恢复 rustup 原来的 `cargo`。

## 平台

| | macOS | Linux | Windows |
|---|---|---|---|
| 发布包 | arm64 | x86_64 | x86_64 |
| 恢复不额外占硬盘的文件系统 | APFS | Btrfs、XFS；ext4 上是整份复制 | NTFS 上是整份复制；ReFS 未试 |
| 共享增量缓存 | 支持 | 支持 | 支持 |
| 后台预热 | 支持 | 支持 | 支持 |
| 测试 | Cargo 测试集和 crateshare 的测试 | 同左，在 CI 里跑 | crateshare 的测试，在 CI 里跑 |
| 实测 | 见下文实测 | 尚未实测 | 尚未实测 |

在 Windows 上，以及没有 Btrfs、XFS 的 Linux 上，新副本照样恢复而不用重编，但每次恢复都是整份复制：省时间，不省硬盘。

## 工作原理

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/flow-zh-dark.svg">
  <img alt="各副本的 cargo build 经过 crateshare：按输入给每个单元算键，库里有且核对通过就恢复，没有就编译后入库。" src=".github/readme/flow-zh-light.svg" width="100%">
</picture>

给一个单元运行 rustc 之前，crateshare 用这些内容给它算键：去掉副本路径后的 rustc 命令行、源码内容、依赖产物的内容、环境变量和工具链。库里有这个键的构建时，先拿这次构建时 rustc 报告的每个输入和本副本逐一核对，再把产物克隆进来、逐个核对哈希，然后回放 rustc 的输出信息。没有就编，编译期间输入没变才存进库。路径一律写成相对路径（`--remap-path-prefix`，构建脚本编的 C 代码用 `-ffile-prefix-map`）；产物里仍带着副本路径的单元，只在那个副本里恢复。库和键的实现在 [crates/crateshare-store](crates/crateshare-store)。

## 优化了什么

| | 效果 | 默认 |
|---|---|---|
| **共享编译结果库** | 别处编过的提交，新开 worktree 直接恢复，不用重编 | 开 |
| **共享构建脚本的运行结果** | 构建脚本和它编的 C 代码只跑一次，不再每个副本各跑一次 | 注册表和 git 依赖默认开；自己的包列出才开 |
| **共享增量缓存** | 新 worktree 里第一次改代码就走增量编译 | 开（`fast-dev`），rustc 1.100+ |
| **后台预热** | 缓存没法共享时，后台给恢复来的 crate 生成本副本的缓存 | 缓存不共享时开 |
| **撤销、切回旧分支** | 别的副本还在用的版本直接恢复 | 开 |
| **`check` / `clippy` / `doc` 复用 `build`** | 编过的依赖不再检查一遍 | 开 |
| **所有项目共用一个库** | 同一卷上的所有项目，一个依赖只编一次 | 开 |
| **并发构建只编一次** | 两个副本同时要同一个单元，一个编、另一个恢复 | 开 |
| **换 `-p` 不重编** | 先测一个包、再测另一个包，共同依赖的 crate 不编第二份 | 关；`unify-features = true` 打开 |
| **精简调试信息** | `dev` 构建更小：自己的 crate 只留行号表，依赖不带调试信息 | 开（`fast-dev`），只作用于 `dev` |
| **不重复存元数据** | `.rlib` 不再内嵌第二份 `.rmeta` | 开（`fast-dev`），只作用于 `dev` |
| **Cranelift** | nightly 上自己的 crate 代码生成更快 | 开（`fast-dev`），装了才生效 |
| **自动清理** | 库保持在 50 GiB 以内，硬盘快满时主动让出空间 | 开 |

<details>
<summary><b>每一项具体做什么、怎么关</b></summary>

<br>

所有开关写在 `.cargo/config.toml` 的 `[crateshare]` 表里。

| 优化 | 做什么 | 实测 | 开关 |
|---|---|---|---|
| **共享编译结果库** | 按输入（源码、依赖的产物、编译参数、环境变量、工具链）给每个编译单元算键，产物在库里只存一份，克隆到每个要用的副本 | 别处编过的提交，新开 worktree：90 秒 → 10–17 秒。5 个 worktree：43.1 GB → 7.7–17.1 GB | `enabled = false`，单条命令用 `CRATESHARE=0` |
| **共享构建脚本的运行结果** | 把 build script 打印的内容和写进 `OUT_DIR` 的文件（含它编出的 C 代码）存进库 | 依赖的构建脚本只跑一次 | `build-scripts`（自己的包）、`unshared-build-scripts` |
| **共享增量缓存** | 各副本编工作区 crate 时直接用库里的 rustc 增量缓存，不再各建一份 | 新 worktree 里第一次改代码：43.8 秒 → 13.7 秒 | `share-incremental` |
| **后台预热** | 增量缓存没法共享时，在后台以低优先级把恢复来的 crate 再编一遍，给本副本生成自己的缓存 | 预热后第一次改代码：22 个 crate 的工作区里 54 秒 → 6.8 秒 | `warm-incremental = false` |
| **撤销、切回旧分支** | 别的副本还在用的版本直接恢复；`keep-for-undo` 另外保留本副本之前的构建 | 撤销两处改动：12.0 秒 → 3.2 秒；开 `keep-for-undo` 是 1.2 秒，多占约 3.5 GB | `keep-for-undo = true` |
| **`check`、`clippy`、`doc` 复用 `build`** | `cargo build` 已编好的第三方库，直接给 `cargo check`、`cargo clippy`、`cargo doc` 和 rust-analyzer 用；条目对不上的库只检查一次，检查结果也入库 | 依赖不用再检查一遍 | `check-reuse-build = false` |
| **所有项目共用一个库** | `$CARGO_HOME` 所在卷上的项目共用 `$CARGO_HOME/crateshare/store` | 同一个依赖、同样的参数，只编一次 | `store = "<路径>"` |
| **并发构建只编一次** | 多个副本同时要编同一个单元时，一个编，其余等它编完直接恢复 | 多个代理同时构建，同一个单元不会编两遍 | — |
| **换 `-p` 不重编** | 构建测试、示例、基准时，功能开关按整个工作区统一，`-p a` 和 `-p b` 用同一份下层 crate。不含这些的构建（`--bins`）、命令行带功能开关的构建和 `private-profiles` 里的档位，仍只按选中的包算 | 50 个包的工作区里改一行，再依次跑 5 条测试或构建不同包的命令：20.3 秒 → 16.1 秒 | `unify-features = true`，默认关 |
| **精简调试信息** | `dev` 档里工作区成员只留行号表，依赖不带调试信息；显式写了 `debug` 的以你的为准 | 写盘、链接、入库都更少 | `lean-dev` |
| **不重复存元数据** | `dev` 档里 `.rlib` 不再内嵌一份 `.rmeta` | 每个库都省硬盘和读写 | `no-embed-metadata` |
| **Cranelift** | nightly 且装了 `rustc-codegen-cranelift-preview` 时，`dev` 档的工作区成员用 Cranelift 生成代码，依赖仍用 LLVM | 代码生成更快 | `cranelift` |
| **并行前端** | 给 rustc 加 `-Zthreads=N`；产物可能每次不一样，缓存命中会变少 | 大 crate 可能更快 | `parallel-frontend`，默认关 |
| **自动清理** | 改代码途经的版本在构建完立即删；库上限 50 GiB；硬盘快满时清掉闲置副本占用的条目；修剪各副本的构建目录，久未构建的副本整个清空；删掉旧格式的库；macOS 上删掉 rustc 留在库旁边的目标文件 | 6 个 worktree 做完基准里全部操作：16.2 GB，清理后 10.2 GB；Cargo 是 51.6 GB | `max-size`、`max-unused`、`max-idle` |

`fast-dev = false` 关掉它统管的四项（共享增量缓存、精简调试信息、不重复存元数据、Cranelift），只用稳定版 rustc 选项，调试信息按你的 profile 来。要发出去的发布构建（默认是 `dist` 档，见 `private-profiles`）从不读写共享库。

</details>

## 实测

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/bench-zh-dark.svg">
  <img alt="nsh，同一提交的 5 个新 worktree：依次构建 122.3 秒，Cargo 449.8 秒；硬盘 7.7 GB，Cargo 43.1 GB；撤销两处改动 3.2 秒，Cargo 12.0 秒。" src=".github/readme/bench-zh-light.svg" width="100%">
</picture>

### 更大的工作区，用现在的代码测

一个有 50 个包、354 个依赖的工作区，用开着增量编译的 `release` 档构建，所以只作用于 `dev` 档的 `lean-dev` 和 `no-embed-metadata` 不起作用。同一台机器，现在的代码用默认设置，对比原版 Cargo 1.100.1，各跑三轮取中位数。新副本是在库里已有这个提交、后台任务都结束之后构建的。

| 操作 | Cargo | crateshare |
|---|---:|---:|
| 库是空的时候第一次构建 | **79.8 秒** | 87.4 秒 |
| 新副本首次构建 | 79.8 秒 | **1.1 秒** |
| 建好马上改主 crate | **16.0 秒** | 17.1 秒 |
| 再改一次 | **15.4 秒** | 15.9 秒 |
| 撤销改动 | 15.5 秒 | **0.3 秒** |
| 新副本加第一次改代码，合计 | 95.9 秒 | **18.2 秒** |
| 新副本里对主 crate 跑 `cargo clippy` | 25.3 秒 | **25.1 秒** |
| 同上，别的副本已经跑过 `cargo clippy` | 25.3 秒 | **17.6 秒** |

这个工作区的根在副本根之下，旁边还有路径依赖；这种布局里，工作区的 crate 同样共享增量缓存。新副本刚恢复完就改，第一次比 Cargo 慢约 1 秒，第二次慢约 0.5 秒；副本用了一阵之后每次改动慢约 0.2 秒（两个建好的副本上交替各改 5 次，中位数 16.4 秒对 16.2 秒）。库是空的时候（第一次用，或升级后键变了、旧条目用不上）没有东西可恢复：第一个副本完整编一遍并入库，从第二个副本起就全部从库里恢复（空库上依次开三个新副本，三轮中位数分别是 87.9 秒、1.6 秒、1.2 秒）。

<details>
<summary><b>nsh 基准的逐项数字</b></summary>

<br>

在 [nsh](https://github.com/longbridge/nsh)（提交 `33b1b50`）上测：`nsh-cli` 的 dev 构建，762 个编译单元。机器是 Apple M4 Pro，14 核、48 GB；全部用 Rust 1.100.0，每组各用一个 Cargo home，同一台机器各跑一轮。硬盘按卷上减少的可用空间算，克隆只算一次。这几轮用的是早先的开发版；之后各副本改为直接使用库里的共享增量缓存（不再各拷一份），`fast-dev` 也改成默认开；这组基准还没有重测。

- **仅稳定选项**：只用稳定版 rustc 选项，调试信息按 profile，相当于 `fast-dev = false`。
- **共享 + 精简**：开 `share-incremental` 和精简调试信息，现在这两项默认就开。

同一提交的 5 个新 worktree，依次构建：

| worktree | Cargo | crateshare，仅稳定选项 | crateshare，共享 + 精简 |
|---|---:|---:|---:|
| 1 | 90.5 秒 | 81.0 秒 | 83.2 秒 |
| 2 | 90.1 秒 | 16.5 秒 | 9.9 秒 |
| 3 | 90.0 秒 | 17.3 秒 | 9.7 秒 |
| 4 | 89.7 秒 | 17.8 秒 | 9.7 秒 |
| 5 | 89.5 秒 | 19.5 秒 | 9.8 秒 |
| **合计** | **449.8 秒** | **152.1 秒** | **122.3 秒** |
| **硬盘** | **43.1 GB** | **17.1 GB** | **7.7 GB** |

接着在这些副本里干活（改代码取三次的中位数）：

| 操作 | Cargo | crateshare，仅稳定选项 | crateshare，共享 + 精简 |
|---|---:|---:|---:|
| 改一个 crate（`nsh-core`） | 12.0 秒 | 11.2 秒 | 11.8 秒 |
| 再改一次 | 11.9 秒 | 11.0 秒 | 11.6 秒 |
| 撤销这两次改动 | 12.0 秒 | 3.2 秒 | 3.2 秒 |
| 两个 worktree 同时改它，都编完 | 19.1 秒 | 16.7 秒 | 18.4 秒 |
| 第 6 个 worktree 首次构建 | 87.7 秒 | 18.2 秒 | 10.7 秒 |
| 建好马上改一处 | 11.9 秒 | 43.8 秒 | 13.7 秒 |
| 后台工作结束后再改 | 11.6 秒 | 10.9 秒 | 12.4 秒 |
| 什么都没改再构建 | 0.4 秒 | 0.4 秒 | 0.4 秒 |
| 硬盘：6 个 worktree 做完以上全部 | 51.6 GB | 25.2 GB | 16.2 GB |
| 同上，清理后 | 51.6 GB | 25.2 GB | 10.2 GB |

数字是怎么来的：

- **后面几个 worktree。** crateshare 恢复了另外 761 个单元，包括构建脚本的运行结果和它们编的 C 代码。`nsh-cli` 把自己的路径编进了产物（`env!("CARGO_MANIFEST_DIR")`），所以两者都要在每个 worktree 里编它。crate 不往产物里写自己路径的项目，可以全部恢复。
- **新 worktree 里第一次改代码。** rustc 只在命令行和生成缓存时一致才复用增量缓存，而稳定版去掉副本路径的办法（`--remap-path-prefix`）本身就带着副本路径。只用稳定选项时，恢复来的 crate 在新 worktree 里没有缓存，要等后台预热生成（这里 13 个 crate 约 110 秒）；在那之前改代码，涉及的 crate 要整编，就是那 43.8 秒。`share-incremental` 改用不稳定选项 `-Zremap-cwd-prefix=.` 编工作区 crate：只对正在编的那个 crate 设 `RUSTC_BOOTSTRAP`，并用 `-Zallow-features=` 关住所有特性门，各副本共用它的缓存。rustc 认不认这样的缓存，每个 rustc 版本试一次：1.100 认，1.95 不认，不认时退回稳定选项。
- **撤销。** 别的副本还在用的直接恢复，只有本副本能用的（这里是 `nsh-cli`）重编。Cargo 要把改动涉及的全部重编。
- **两个 worktree 同时编**，各在自己的 `target` 里。两边要同一个单元时，一边编，另一边恢复。
- **硬盘。** 每个单元的每个版本在库里只存一份，克隆到用它的副本。「共享 + 精简」清理后的数字，是 `cargo crateshare gc` 收回闲置 10 分钟的增量缓存之后量的。

测试脚本是 [bench/worktrees.sh](crates/crateshare-tools/bench/worktrees.sh)，结果在 [bench/results/bench.txt](crates/crateshare-tools/bench/results/bench.txt)。

</details>

## 和原版 Cargo 对比

| | Cargo | crateshare |
|---|---|---|
| 别处编过的提交，新开 worktree | 全部重编 | 恢复；只编把自己路径写进产物的 crate |
| 你自己的 crate | 每个 worktree 各编一份 | 共享，带构建脚本的也行 |
| 依赖的构建脚本 | 每个 `target` 各跑一次 | 跑一次；每次恢复都核对它读过的东西 |
| 自己包的构建脚本 | 每个 `target` 各跑一次 | 列出的包共享 |
| 跨项目共享依赖 | 不共享 | 同一卷上的所有项目共享 |
| `check` / `clippy` / `doc` | 各自编依赖 | 复用 build 的依赖；条目核对不过时，该库只检查一次，检查结果也入库 |
| 产物放哪 | `./target` | Cargo 原来放哪就放哪；库和它们在同一卷 |
| 凭什么判断能复用 | 文件修改时间 | rustc 和构建脚本报告的全部输入的内容，每次恢复都重新核对（256 位 BLAKE3） |
| 新 worktree 的增量缓存 | 第一次改代码时生成 | 共享（只对正在编的 crate 设 `RUSTC_BOOTSTRAP`，特性门关住）；共享不了的在后台预热 |
| dev 构建的调试信息 | 按 profile | 精简；`fast-dev = false` 按你的 profile |
| 撤销改动 | 重编 | 只编把自己路径写进产物的；开 `keep-for-undo` 这部分也能恢复 |
| macOS 上 rustc 留下的目标文件 | 越堆越多 | 库旁边的会删；程序旁边只留最后一次编译的 |
| 清理 | 不清 | 自动，上限 50 GiB，硬盘快满时加紧清；在用副本要用的不删 |
| 并发构建 | 各编各的 | 同一个单元一个编、其余恢复 |
| 编了什么、为什么编 | — | `cargo crateshare why` |
| 每个副本占多少硬盘 | — | `cargo crateshare usage` |
| 更新 | rustup | 每天，从本仓库的发布拉取，校验 SSH 签名；可固定版本或关闭 |
| 跟上游 | — | 跟进 Cargo 每个稳定版，以 Cargo 自己的测试集为门槛 |

## 命令

| | |
|---|---|
| `cargo crateshare status` | 装的版本、守护状态、这里用的库 |
| `cargo crateshare why` | 上次构建哪些单元是编的而不是恢复的，原因是什么 |
| `cargo crateshare usage` | 库的大小，以及每个使用它的副本的大小 |
| `cargo crateshare sources <程序>` | 链接进这个程序的单元各是在哪编的 |
| `cargo crateshare gc` | 马上清理库（平时会自动运行）；`-n` 只列出会删什么 |
| `cargo crateshare update` | 签名核对通过后安装最新发布 |
| `cargo crateshare uninstall` | 卸载 crateshare，恢复 rustup 的 `cargo` |
| `CRATESHARE=0 cargo …` | 这次构建不用库 |
| `CRATESHARE=stock cargo …` | 运行工具链自带的 Cargo |

在 `$CARGO_HOME` 所在的卷上，所有项目共用 `$CARGO_HOME/crateshare/store`；在别的卷上，git 仓库用自己的 `.git/crateshare`。要让别的卷上的几个仓库共用一个库，在它们上层的 `.cargo/config.toml` 里指定：

```toml
[crateshare]
store = "/path/on/the/same/volume"
build-scripts = ["my-sys"]   # 构建脚本运行结果可以共享的自己的包
max-size = "40GB"            # 库的上限，默认 50 GiB
```

全部选项、构建脚本的规则、清理和增量缓存的细节、完整的限制清单，见 [crates/crateshare-tools/README.md](crates/crateshare-tools/README.md)（英文）。

<details>
<summary><b><code>install</code> 改了什么、更新、手动校验发布包</b></summary>

<br>

`install` 把 rustup 的 `cargo` 代理挪到一边（只改名：这个代理就是 rustup 本身），在原位置放一个启动器。启动器按 rustup 的规则选工具链（`cargo +toolchain`、`RUSTUP_TOOLCHAIN`、`rust-toolchain.toml`），再用那个工具链的 rustc 运行 crateshare；Rust 1.95 以前的工具链运行它自带的 Cargo。`rustup self update` 会把代理放回去，所以 `install` 会关掉 rustup 的自动自更新，并在 macOS 和 Linux 上装一个守护（LaunchAgent 或 systemd 用户路径单元，`$CARGO_HOME/bin` 有变化时触发；`--no-guard` 可跳过），把启动器放回原位。发布版会在 `cargo -V` 里注明自己：`cargo 1.100.0 (…) (crateshare v1.100.0-cs.1)`。

`cargo crateshare update` 在 SSH 签名和校验和都通过后安装最新发布；签名由 crateshare 自己校验，不需要 OpenSSH。crateshare 每天也会在后台自己查一次。`CRATESHARE_UPDATE=0`，或在 `$CARGO_HOME/config.toml` 的 `[crateshare]` 里写 `update = false` 或某个版本号（`update = "v1.100.0-cs.1"`），可以关掉或固定版本。

自己校验下载的包（需要 OpenSSH 8.1 及以上；Windows 自带的 OpenSSH 9.5p1 执行 `-Y verify` 不返回）：

```sh
tag=v1.100.0-cs.1
base=https://github.com/sunflowerfa/crateshare/releases/download/$tag
curl -LO $base/SHA256SUMS -LO $base/SHA256SUMS.sig
echo 'crateshare-release namespaces="crateshare-release" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPVqzXagof/W89iiwdnnyAG43wY1gEv2kA5bT4nXdHxM' > allowed_signers
ssh-keygen -Y verify -f allowed_signers -I crateshare-release -n crateshare-release -s SHA256SUMS.sig < SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
```

或者从源码编：

```sh
cargo build --release -p cargo -p crateshare-tools
target/release/cargo-crateshare install --from target/release
```

</details>

### 一台机器上跑多个代理

每次构建都会占满所有核。多个代理同时构建时，给每个会话设 `CARGO_BUILD_JOBS` = 核数 ÷ 同时构建数。在 12 核、16 GB 的机器上同时从头编 3 份 Cargo，每份 4 个任务比每份 12 个少用 9.6% 的时间（只测了一轮，两边都没用到交换空间）。

## 跟随上游 Cargo

crateshare 就是 Cargo，新增的代码放在单独的文件里；改到的 Cargo 原有文件只差几十行。定时工作流在 Cargo 每个稳定版（`rust-1.N.0`）发布后合并进来，跑 Cargo 和 crateshare 两套测试，都过了就发布。每周还会试合一次 Cargo 的 `master`，提前看到冲突。历史只合并，不改写。

## 限制

- 把自己路径编进产物的 crate，每个副本都要编。
- 共享增量缓存要求 rustc 认这样的缓存（1.100 认，1.95 不认）。不认时，恢复来的 crate 要等后台预热完才在本副本有增量缓存。
- 自己包的构建脚本，没列进 `build-scripts` 的每个副本都跑。脚本没声明就读的东西不在核对范围内，所以读过脚本再把包列进去。
- 库必须和构建目录在同一个卷上，否则关闭共享并给出警告。

完整清单见[这里](crates/crateshare-tools/README.md#limits)。

## 许可证

和 Cargo 一样：MIT 或 Apache-2.0，见 [LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE) 和 [LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY)。crateshare 是 [rust-lang/cargo](https://github.com/rust-lang/cargo) 的分支；Cargo 本身的用法见 [The Cargo Book](https://doc.rust-lang.org/cargo/)。
