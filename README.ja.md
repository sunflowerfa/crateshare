<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/hero-ja-dark.svg">
    <img alt="crateshare：各 crate を一度だけビルドし、すべてのチェックアウトで復元する。Cargo に加えたもの：共有ユニットストア、ファイルクローンによる復元、内容による検証、一度だけ動くビルドスクリプト、共有インクリメンタルキャッシュ、build を再利用する check と clippy、並行ビルドでも一度だけのコンパイル、自動クリーンアップ。" src=".github/readme/hero-ja-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/sunflowerfa/crateshare/releases"><img alt="Release" src="https://img.shields.io/github/v/release/sunflowerfa/crateshare?style=flat-square&color=2563eb&label=release"></a>
  <a href="#ライセンス"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-2563eb?style=flat-square"></a>
  <img alt="Platforms: macOS, Linux, Windows" src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-2563eb?style=flat-square">
  <img alt="Rust 1.95 or later" src="https://img.shields.io/badge/rust-1.95%2B-2563eb?style=flat-square">
  <a href="https://github.com/sunflowerfa/crateshare/actions/workflows/crateshare-tests.yml"><img alt="Tests" src="https://img.shields.io/github/actions/workflow/status/sunflowerfa/crateshare/crateshare-tests.yml?branch=main&style=flat-square&label=tests"></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <b>日本語</b>
</p>

git worktree、クローン、複数のコーディングエージェントがそれぞれ作業するコピー。Cargo では、どれもすべてを最初からビルドし、成果物を個別に持ちます。**crateshare** は、これらのチェックアウトで共有するビルド済みユニットのストアを持ちます。チェックアウトは、ほかのチェックアウトが同じ入力でまだコンパイルしていないものだけをコンパイルし、残りはファイルのクローンとして復元するので、追加のディスク容量を使いません（APFS、Btrfs、XFS）。プロジェクト側の変更は不要です。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/stats-ja-dark.svg">
  <img alt="新しいチェックアウトの初回ビルド 1.1 秒（Cargo 79.8 秒）。5 つの worktree のディスク 7.7 GB（Cargo 43.1 GB）。編集を元に戻す 0.3 秒（Cargo 15.5 秒）。" src=".github/readme/stats-ja-light.svg" width="100%">
</picture>

> [!NOTE]
> crateshare は [Cargo](https://github.com/rust-lang/cargo) のフォークで、独立して保守しています。Rust の公式プロジェクトではなく、Rust プロジェクトや Cargo チームとは関係ありません。Cargo の各安定版に追従し、Cargo 本来の機能と動作はそのままです。

## クイックスタート

Apple シリコンの macOS の場合（Linux は target を `x86_64-unknown-linux-gnu` に。Windows 版と過去のリリースは[リリースページ](https://github.com/sunflowerfa/crateshare/releases)にあります）：

```sh
tag=v1.100.0-cs.1 target=aarch64-apple-darwin
curl -LO https://github.com/sunflowerfa/crateshare/releases/download/$tag/crateshare-$tag-$target.tar.gz
tar xzf crateshare-$tag-$target.tar.gz
crateshare-$tag-$target/cargo-crateshare install --from crateshare-$tag-$target
```

これだけです。すべてのプロジェクトで `cargo build`、`cargo test` などが crateshare を通るようになり、`cargo crateshare status` で使用中のストアを確認できます。`cargo crateshare uninstall` で rustup の `cargo` に戻ります。

## プラットフォーム

| | macOS | Linux | Windows |
|---|---|---|---|
| リリース | arm64 | x86_64 | x86_64 |
| 追加のディスクなしで復元できるファイルシステム | APFS | Btrfs、XFS。ext4 では完全なコピー | NTFS では完全なコピー。ReFS は未検証 |
| インクリメンタルキャッシュの共有 | 対応 | 対応 | 対応 |
| バックグラウンドのウォームアップ | 対応 | 対応 | 対応 |
| テスト | Cargo のテストスイートと crateshare のテスト | 同上、CI で実行 | crateshare のテスト、CI で実行 |
| 実測 | 下記のベンチマーク | まだ | まだ |

Windows と、Btrfs・XFS のない Linux でも、新しいチェックアウトはコンパイルせずに復元しますが、復元のたびに完全なコピーになります。時間は短縮できますが、ディスクは節約できません。

## 仕組み

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/flow-ja-dark.svg">
  <img alt="各チェックアウトの cargo build は crateshare を通り、入力からユニットをキー化し、ストアにあれば検証して復元、なければコンパイルして保存する。" src=".github/readme/flow-ja-light.svg" width="100%">
</picture>

ユニットに対して rustc を実行する前に、crateshare は次の内容からキーを作ります：チェックアウトのパスを除いた rustc の呼び出し、ソースの内容、依存先の成果物の内容、環境変数、ツールチェーン。そのキーのビルドがストアにあれば、そのビルドで rustc が報告したすべての入力をこのチェックアウトと照合し、成果物をクローンしてそれぞれのハッシュを検証し、rustc のメッセージを再生します。なければコンパイルし、コンパイル中に入力が変わらなかった場合だけ結果を保存します。パスは相対パスで書き込まれます（`--remap-path-prefix`、ビルドスクリプトがコンパイルする C には `-ffile-prefix-map`）。成果物にまだチェックアウトのパスが含まれるユニットは、そのチェックアウトでのみ復元されます。ストアとキーの実装は [crates/crateshare-store](crates/crateshare-store) にあります。

## 最適化の内容

| | 得られるもの | 既定 |
|---|---|---|
| **ビルド結果の共有ストア** | 別の場所でビルド済みのコミットなら、新しい worktree はコンパイルせず復元 | 有効 |
| **ビルドスクリプト実行結果の共有** | ビルドスクリプトとそれがコンパイルする C コードを、チェックアウトごとではなく一度だけ実行 | レジストリと git の依存は有効。自分のパッケージは列挙したときのみ |
| **インクリメンタルキャッシュの共有** | 新しい worktree での最初の編集からインクリメンタルにコンパイル | 有効（`fast-dev`）、rustc 1.100+ |
| **バックグラウンドのウォームアップ** | キャッシュを共有できない場合、復元した crate のキャッシュをバックグラウンドで作成 | キャッシュを共有しない場合 |
| **元に戻す・ブランチに戻る** | ほかのチェックアウトがまだ使っているバージョンを復元 | 有効 |
| **`check` / `clippy` / `doc` が `build` を再利用** | ビルド済みの依存を二度チェックしない | 有効 |
| **全プロジェクトで一つのストア** | 同じボリューム上の全プロジェクトで、依存は一度だけビルド | 有効 |
| **同時ビルドでもコンパイルは一度** | 2 つのチェックアウトが同時に同じユニットを必要とすると、一方がコンパイルし、もう一方が復元 | 有効 |
| **`-p` を変えても再コンパイルしない** | パッケージを順にテストしても、共通の crate を二度コンパイルしない | 無効。`unify-features = true` で有効 |
| **デバッグ情報の軽量化** | `dev` ビルドを小さく：自分の crate は行テーブルのみ、依存はなし | 有効（`fast-dev`）、`dev` のみ |
| **メタデータの二重保存をやめる** | `.rlib` に `.rmeta` の複製を埋め込まない | 有効（`fast-dev`）、`dev` のみ |
| **Cranelift** | nightly で自分の crate のコード生成が速くなる | 有効（`fast-dev`）、インストール時のみ |
| **自動クリーンアップ** | ストアを 50 GiB 以内に保ち、ディスクが残り少なければ空ける | 有効 |

<details>
<summary><b>それぞれの内容と無効にする方法</b></summary>

<br>

設定はすべて `.cargo/config.toml` の `[crateshare]` テーブルに書きます。

| 最適化 | 内容 | 実測 | 設定 |
|---|---|---|---|
| **ビルド結果の共有ストア** | 各ユニットを入力（ソース、依存先の成果物、フラグ、環境変数、ツールチェーン）からキー化し、成果物をストアに一度だけ保存して、必要なチェックアウトにクローンする | 別の場所でビルド済みのコミットで新しい worktree：90 秒 → 10〜17 秒。5 つの worktree：43.1 GB → 7.7〜17.1 GB | `enabled = false`、コマンド単位なら `CRATESHARE=0` |
| **ビルドスクリプト実行結果の共有** | build script の出力と `OUT_DIR` に書いたファイル（コンパイルした C コードを含む）を保存する | 依存クレートのビルドスクリプトは一度だけ実行 | `build-scripts`（自分のパッケージ）、`unshared-build-scripts` |
| **インクリメンタルキャッシュの共有** | ワークスペースの crate をコンパイルするとき、チェックアウトごとにキャッシュを作らず、ストア内の rustc インクリメンタルキャッシュを直接使う | 新しい worktree での最初の編集：43.8 秒 → 13.7 秒 | `share-incremental` |
| **バックグラウンドのウォームアップ** | キャッシュを共有できない場合、復元した crate をバックグラウンドで低優先度のまま再コンパイルし、チェックアウト自身のキャッシュを作る | ウォームアップ後の最初の編集：22 crate のワークスペースで 54 秒 → 6.8 秒 | `warm-incremental = false` |
| **元に戻す・ブランチに戻る** | ほかのチェックアウトがまだ使っているバージョンを復元する。`keep-for-undo` はこのチェックアウトの以前のビルドも残す | 2 つの編集を元に戻す：12.0 秒 → 3.2 秒。`keep-for-undo` なら 1.2 秒（約 3.5 GB 増） | `keep-for-undo = true` |
| **`check`・`clippy`・`doc` が `build` を再利用** | `cargo build` でビルド済みのサードパーティライブラリを、`cargo check`、`cargo clippy`、`cargo doc`、rust-analyzer がそのまま使う。エントリが一致しないライブラリは一度だけチェックし、その結果もストアに入れる | 依存クレートを二度チェックしない | `check-reuse-build = false` |
| **全プロジェクトで一つのストア** | `$CARGO_HOME` と同じボリューム上のプロジェクトは `$CARGO_HOME/crateshare/store` を共有する | 同じフラグの同じ依存は一度だけビルド | `store = "<パス>"` |
| **同時ビルドでもコンパイルは一度** | 複数のチェックアウトが同時に同じユニットを必要とすると、一つがコンパイルし、ほかは完了を待って復元する | 並行してビルドするエージェントが同じユニットを二度コンパイルしない | — |
| **`-p` を変えても再コンパイルしない** | テスト・example・ベンチのビルドでは、フィーチャーをワークスペース全体で統一し、`-p a` と `-p b` が下位の crate の同じビルドを使う。これらを含まないビルド（`--bins`）、フィーチャーのフラグを付けたビルド、`private-profiles` のプロファイルは、選択したパッケージだけで決まる | 50 パッケージのワークスペースで 1 行編集し、別々のパッケージをテスト・ビルドする 5 つのコマンドを順に実行：20.3 秒 → 16.1 秒 | `unify-features = true`、既定は無効 |
| **デバッグ情報の軽量化** | `dev` プロファイルで、ワークスペースのメンバーは行テーブルのみ、依存クレートはデバッグ情報なし。`debug` を明示した設定が優先 | 書き込み・リンク・保存の量が減る | `lean-dev` |
| **メタデータの二重保存をやめる** | `dev` プロファイルで、`.rlib` に `.rmeta` の複製を埋め込まない | ライブラリごとにディスクと I/O を節約 | `no-embed-metadata` |
| **Cranelift** | nightly で `rustc-codegen-cranelift-preview` が入っていれば、`dev` プロファイルのワークスペースメンバーを Cranelift でコンパイルする。依存クレートは LLVM のまま | コード生成が速くなる | `cranelift` |
| **並列フロントエンド** | rustc に `-Zthreads=N` を渡す。成果物が実行ごとに変わることがあり、キャッシュのヒットが減る | 大きな crate が速くなることがある | `parallel-frontend`、既定は無効 |
| **自動クリーンアップ** | 編集途中のバージョンはビルド直後に削除。ストアの上限は 50 GiB。ディスクが残り少ないと、使われていないチェックアウトの分を削除。ビルドディレクトリも整理し、長く使われていないものは空にする。古い形式のストアも削除。macOS では rustc がライブラリの横に残すオブジェクトファイルを削除 | ベンチマークの操作をすべて終えた 6 つの worktree：16.2 GB、整理後 10.2 GB（Cargo は 51.6 GB） | `max-size`、`max-unused`、`max-idle` |

`fast-dev = false` にすると、まとめている 4 つのオプション（インクリメンタルキャッシュの共有、デバッグ情報の軽量化、メタデータの二重保存をやめる、Cranelift）を無効にし、安定版 rustc のオプションとプロファイルどおりのデバッグ情報だけを使います。配布用のリリースビルド（既定では `dist`、`private-profiles` を参照）はストアを読み書きしません。

</details>

## ベンチマーク

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/bench-ja-dark.svg">
  <img alt="nsh、同じコミットの新しい worktree を 5 つ：順にビルドして 122.3 秒（Cargo 449.8 秒）、ディスク 7.7 GB（Cargo 43.1 GB）、2 つの編集を元に戻して 3.2 秒（Cargo 12.0 秒）。" src=".github/readme/bench-ja-light.svg" width="100%">
</picture>

### より大きなワークスペース（現在のコード）

50 パッケージ・354 依存のワークスペースを、インクリメンタルコンパイルを有効にした `release` プロファイルでビルドしました。そのため `dev` プロファイルにのみ効く `lean-dev` と `no-embed-metadata` は関係しません。同じマシンで、既定設定の現在のコードと標準の Cargo 1.100.1 を各 3 回計測し、中央値を載せています。新しいチェックアウトは、そのコミットがストアにあり、バックグラウンドの処理がすべて終わった状態でビルドしました。

| 操作 | Cargo | crateshare |
|---|---:|---:|
| ストアが空のときの最初のビルド | **79.8 秒** | 87.4 秒 |
| 新しいチェックアウトの初回ビルド | 79.8 秒 | **1.1 秒** |
| その直後にメインの crate を編集 | **16.0 秒** | 17.1 秒 |
| もう一度編集 | **15.4 秒** | 15.9 秒 |
| 編集を元に戻す | 15.5 秒 | **0.3 秒** |
| 新しいチェックアウトと最初の編集の合計 | 95.9 秒 | **18.2 秒** |
| 新しいチェックアウトでメインの crate に `cargo clippy` | 25.3 秒 | **25.1 秒** |
| 同じ操作を、別のチェックアウトが `cargo clippy` を実行した後に | 25.3 秒 | **17.6 秒** |

このワークスペースのルートはチェックアウトのルートより下にあり、隣にパス依存があります。この構成でも、ワークスペースの crate はインクリメンタルキャッシュを共有します。新しいチェックアウトを復元した直後は、最初の編集が Cargo より約 1 秒、2 回目が約 0.5 秒遅くなります。チェックアウトをしばらく使った後は、1 回の編集につき約 0.2 秒の差です（ビルド済みの 2 つのチェックアウトで交互に 5 回ずつ編集した中央値は 16.4 秒と 16.2 秒）。ストアが空のとき（初めて使うとき、またはキーが変わって古いエントリが使えなくなるアップグレードの後）は復元するものがありません。最初のチェックアウトがすべてをビルドしてストアに入れ、2 つ目以降のチェックアウトはすべてを復元します（空のストアで新しいチェックアウトを 3 つ続けて開いたときの 3 回の中央値は 87.9 秒、1.6 秒、1.2 秒）。

<details>
<summary><b>nsh ベンチマークの詳細</b></summary>

<br>

[nsh](https://github.com/longbridge/nsh)（コミット `33b1b50`）の `nsh-cli` の dev ビルド（762 ユニット）で計測しました。マシンは Apple M4 Pro（14 コア、48 GB）、すべて Rust 1.100.0、構成ごとに別の Cargo home を使い、同じマシンで各 1 回実行しました。ディスクはボリュームの空き容量の減少分で、クローンは一度だけ数えています。計測に使ったのは以前の開発版です。その後、各チェックアウトがストア内の共有インクリメンタルキャッシュを（コピーではなく）直接使うようになり、`fast-dev` が既定になりました。このベンチマークはまだ再計測していません。

- **安定版のみ**：安定版 rustc のオプションとプロファイルどおりのデバッグ情報。`fast-dev = false` に相当。
- **共有 + 軽量**：`share-incremental` と軽量なデバッグ情報。現在はどちらも既定で有効です。

同じコミットの新しい worktree を 5 つ、順にビルド：

| worktree | Cargo | crateshare、安定版のみ | crateshare、共有 + 軽量 |
|---|---:|---:|---:|
| 1 | 90.5 秒 | 81.0 秒 | 83.2 秒 |
| 2 | 90.1 秒 | 16.5 秒 | 9.9 秒 |
| 3 | 90.0 秒 | 17.3 秒 | 9.7 秒 |
| 4 | 89.7 秒 | 17.8 秒 | 9.7 秒 |
| 5 | 89.5 秒 | 19.5 秒 | 9.8 秒 |
| **合計** | **449.8 秒** | **152.1 秒** | **122.3 秒** |
| **ディスク** | **43.1 GB** | **17.1 GB** | **7.7 GB** |

続いて、それらの中で作業（編集は 3 回の中央値）：

| 操作 | Cargo | crateshare、安定版のみ | crateshare、共有 + 軽量 |
|---|---:|---:|---:|
| crate（`nsh-core`）を編集 | 12.0 秒 | 11.2 秒 | 11.8 秒 |
| もう一度編集 | 11.9 秒 | 11.0 秒 | 11.6 秒 |
| 2 つの編集を元に戻す | 12.0 秒 | 3.2 秒 | 3.2 秒 |
| 2 つの worktree で同時に編集し、両方完了 | 19.1 秒 | 16.7 秒 | 18.4 秒 |
| 6 つ目の worktree の初回ビルド | 87.7 秒 | 18.2 秒 | 10.7 秒 |
| その直後に編集 | 11.9 秒 | 43.8 秒 | 13.7 秒 |
| バックグラウンド処理の終了後に編集 | 11.6 秒 | 10.9 秒 | 12.4 秒 |
| 変更なしでビルド | 0.4 秒 | 0.4 秒 | 0.4 秒 |
| ディスク：以上をすべて終えた 6 つの worktree | 51.6 GB | 25.2 GB | 16.2 GB |
| 同上、整理後 | 51.6 GB | 25.2 GB | 10.2 GB |

数値の背景：

- **2 つ目以降の worktree。** crateshare はほかの 761 ユニットを、ビルドスクリプトの実行結果とそれがコンパイルする C コードも含めて復元します。`nsh-cli` は自身のパスを成果物に埋め込む（`env!("CARGO_MANIFEST_DIR")`）ため、どちらでも worktree ごとにコンパイルされます。自身のパスを埋め込まないプロジェクトなら、すべて復元できます。
- **新しい worktree での最初の編集。** rustc は、キャッシュを作ったときと同じコマンドラインでなければインクリメンタルキャッシュを再利用しません。一方、成果物からチェックアウトのパスを除く安定版の方法（`--remap-path-prefix`）は、そのパス自体をコマンドラインに含みます。安定版のオプションだけでは、復元した crate は新しい worktree でキャッシュを持たず、バックグラウンドのウォームアップ（ここでは 13 crate で約 110 秒）を待つ必要があります。それまでに編集すると、関係する crate は全体をコンパイルし直すことになり、これが 43.8 秒です。`share-incremental` は代わりに不安定オプション `-Zremap-cwd-prefix=.` でワークスペースの crate をコンパイルします。`RUSTC_BOOTSTRAP` はコンパイル中の crate にだけ設定し、`-Zallow-features=` ですべての feature gate を閉じたままにします。こうして作ったキャッシュを全チェックアウトで共有します。rustc がこのキャッシュを再利用するかは rustc ごとに一度試します。1.100 は再利用し、1.95 はしないため、その場合は安定版のオプションに戻ります。
- **元に戻す。** ほかのチェックアウトが使っているものは復元し、このチェックアウトにしか使えないもの（ここでは `nsh-cli`）だけをコンパイルします。Cargo は編集が影響したものをすべてコンパイルし直します。
- **2 つの worktree での同時ビルド**は、それぞれ自分の `target` で行われます。同じユニットが必要な場合は、一方がコンパイルし、もう一方が復元します。
- **ディスク。** 各ユニットの各バージョンはストアに一度だけ保存され、使うチェックアウトにクローンされます。「共有 + 軽量」の整理後の値は、`cargo crateshare gc` が 10 分間使われていないインクリメンタルキャッシュを回収した後のものです。

計測スクリプトは [bench/worktrees.sh](crates/crateshare-tools/bench/worktrees.sh)、結果は [bench/results/bench.txt](crates/crateshare-tools/bench/results/bench.txt) にあります。

</details>

## 標準の Cargo との比較

| | Cargo | crateshare |
|---|---|---|
| 別の場所でビルド済みのコミットで新しい worktree | すべてビルド | 復元。自身のパスを埋め込むものだけコンパイル |
| 自分の crate | worktree ごとにビルド | 共有（ビルドスクリプトを持つ crate も） |
| 依存クレートのビルドスクリプト | `target` ごとに実行 | 一度だけ実行。復元のたびに読んだ内容を検証 |
| 自分のパッケージのビルドスクリプト | `target` ごとに実行 | 列挙したパッケージは共有 |
| プロジェクト間での依存の共有 | なし | 同じボリューム上の全プロジェクトで共有 |
| `check` / `clippy` / `doc` | 依存を個別にビルド | build の依存を再利用。エントリの検証に失敗したら、そのライブラリを一度だけチェックし、結果もストアに入れる |
| ビルドの置き場所 | `./target` | Cargo と同じ場所。ストアは同じボリューム |
| 再利用の判断基準 | ファイルの更新時刻 | rustc とビルドスクリプトが報告するすべての入力の内容。復元のたびに再検証（256 ビット BLAKE3） |
| 新しい worktree のインクリメンタルキャッシュ | 最初の編集で作成 | 共有（コンパイル中の crate にだけ `RUSTC_BOOTSTRAP`、feature gate は閉じたまま）。共有できない場合はバックグラウンドでウォームアップ |
| dev ビルドのデバッグ情報 | プロファイルどおり | 軽量。`fast-dev = false` でプロファイルどおり |
| 編集を元に戻す | 再コンパイル | 自身のパスを埋め込むものだけコンパイル。`keep-for-undo` ならそれも復元 |
| macOS で rustc が残すオブジェクトファイル | 溜まり続ける | ライブラリの横のものを削除。プログラムの横は最後のコンパイル分だけ残す |
| クリーンアップ | なし | 自動。上限 50 GiB、ディスク残量が少ないときの保護あり。使用中のチェックアウトに必要なものは残す |
| 同時ビルド | それぞれがすべてコンパイル | 同じユニットは一つがコンパイルし、ほかは復元 |
| 何をなぜコンパイルしたか | — | `cargo crateshare why` |
| チェックアウトごとのディスク使用量 | — | `cargo crateshare usage` |
| 更新 | rustup | 毎日、このリポジトリのリリースから。SSH 署名を検証。固定・無効化も可能 |
| 上流への追従 | — | Cargo の各安定版に追従。Cargo 自身のテストスイートを通過条件とする |

## コマンド

| | |
|---|---|
| `cargo crateshare status` | インストールされたリリース、ガードの状態、ここで使うストア |
| `cargo crateshare why` | 前回のビルドで、復元せずにコンパイルしたものとその理由 |
| `cargo crateshare usage` | ストアと、それを使う各チェックアウトのサイズ |
| `cargo crateshare sources <プログラム>` | プログラムにリンクされたユニットがどこでビルドされたか |
| `cargo crateshare gc` | ストアを今すぐ整理（普段は自動で実行）。`-n` で削除対象の表示のみ |
| `cargo crateshare update` | 署名を検証したうえで最新のリリースをインストール |
| `cargo crateshare uninstall` | crateshare を削除し、rustup の `cargo` に戻す |
| `CRATESHARE=0 cargo …` | ストアを使わずにビルド |
| `CRATESHARE=stock cargo …` | ツールチェーン付属の Cargo を実行 |

`$CARGO_HOME` と同じボリュームでは全プロジェクトが `$CARGO_HOME/crateshare/store` を共有し、別のボリュームでは git リポジトリごとに `.git/crateshare` を使います。別のボリュームにある複数のリポジトリで共有するには、それらより上の `.cargo/config.toml` でストアを指定します。

```toml
[crateshare]
store = "/path/on/the/same/volume"
build-scripts = ["my-sys"]   # ビルドスクリプトの実行結果を共有する自分のパッケージ
max-size = "40GB"            # ストアの上限。既定は 50 GiB
```

すべてのオプション、ビルドスクリプトの規則、クリーンアップとインクリメンタルキャッシュの詳細、制限の一覧は [crates/crateshare-tools/README.md](crates/crateshare-tools/README.md)（英語）にあります。

<details>
<summary><b><code>install</code> が変更するもの、更新、リリースの手動検証</b></summary>

<br>

`install` は rustup の `cargo` プロキシを脇に移し（名前を変えるだけです。このプロキシは rustup 本体です）、その場所にランチャーを置きます。ランチャーは rustup と同じ規則でツールチェーンを選び（`cargo +toolchain`、`RUSTUP_TOOLCHAIN`、`rust-toolchain.toml`）、そのツールチェーンの rustc で crateshare を実行します。Rust 1.95 より古いツールチェーンでは、そのツールチェーン自身の Cargo を実行します。`rustup self update` はプロキシを元に戻してしまうため、`install` は rustup の自動セルフアップデートを無効にし、macOS と Linux ではガード（LaunchAgent または systemd ユーザーの path ユニット。`$CARGO_HOME/bin` が変わると起動。`--no-guard` で省略可）を入れて、ランチャーを元に戻します。リリース版は `cargo -V` に自身を表示します：`cargo 1.100.0 (…) (crateshare v1.100.0-cs.1)`。

`cargo crateshare update` は、SSH 署名とチェックサムを検証したうえで最新のリリースをインストールします。署名は crateshare 自身が検証するため、OpenSSH は不要です。crateshare は 1 日に 1 回、バックグラウンドで自動的にも確認します。`CRATESHARE_UPDATE=0`、または `$CARGO_HOME/config.toml` の `[crateshare]` に `update = false` やリリース名（`update = "v1.100.0-cs.1"`）を書くと、無効化または固定できます。

ダウンロードを自分で検証するには（OpenSSH 8.1 以降。Windows 付属の OpenSSH 9.5p1 では `-Y verify` が終了しません）：

```sh
tag=v1.100.0-cs.1
base=https://github.com/sunflowerfa/crateshare/releases/download/$tag
curl -LO $base/SHA256SUMS -LO $base/SHA256SUMS.sig
echo 'crateshare-release namespaces="crateshare-release" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPVqzXagof/W89iiwdnnyAG43wY1gEv2kA5bT4nXdHxM' > allowed_signers
ssh-keygen -Y verify -f allowed_signers -I crateshare-release -n crateshare-release -s SHA256SUMS.sig < SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
```

ソースからビルドする場合：

```sh
cargo build --release -p cargo -p crateshare-tools
target/release/cargo-crateshare install --from target/release
```

</details>

### 1 台のマシンで複数のエージェントを動かす

ビルドはそれぞれ全コアを使います。複数のエージェントが同時にビルドする場合は、各セッションに `CARGO_BUILD_JOBS` = コア数 ÷ 同時ビルド数 を設定してください。12 コア・16 GB のマシンで Cargo を 3 つ同時にクリーンビルドしたところ、各 4 ジョブのほうが各 12 ジョブより 9.6% 短くなりました（1 回の計測。どちらもスワップは発生せず）。

## Cargo への追従

crateshare は Cargo そのもので、追加部分は独立したファイルに置いています。変更している Cargo の既存ファイルとの差分は数十行です。定期実行のワークフローが、Cargo の各安定版（`rust-1.N.0`）の公開後にそれをマージし、Cargo と crateshare の両方のテストを実行して、通ればリリースします。週に一度 Cargo の `master` とのマージも試し、今後の衝突を事前に把握します。履歴はマージのみで、書き換えません。

## 制限

- 自身のパスを成果物に埋め込む crate は、チェックアウトごとにコンパイルされます。
- インクリメンタルキャッシュの共有には、そのキャッシュを再利用する rustc（1.100 は可、1.95 は不可）が必要です。それ以外では、復元した crate はバックグラウンドのウォームアップが終わるまでそのチェックアウトにインクリメンタルキャッシュを持ちません。
- 自分のパッケージのビルドスクリプトは、`build-scripts` に列挙しない限りチェックアウトごとに実行されます。スクリプトが宣言せずに読むものは検証されないため、スクリプトを読んでから列挙してください。
- ストアはビルドディレクトリと同じボリュームに置く必要があります。そうでない場合は警告を出して共有を無効にします。

すべての制限は[こちら](crates/crateshare-tools/README.md#limits)。

## ライセンス

Cargo と同じく MIT または Apache-2.0 です。[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)、[LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY) を参照してください。crateshare は [rust-lang/cargo](https://github.com/rust-lang/cargo) のフォークです。Cargo 自体については [The Cargo Book](https://doc.rust-lang.org/cargo/) を参照してください。
