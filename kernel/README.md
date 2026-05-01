# RoboNux kernel（実験）

このディレクトリは **このリポジトリ内で x86_64 の最小カーネル**をビルドするためのワークスペースです（`rust-osdev/bootloader` + `bootloader_api`）。

## 前提

- `rustup`（**nightly** が `kernel/rust-toolchain.toml` で指定されます）
- コンポーネント: `llvm-tools`, `rust-src`, ターゲット `x86_64-unknown-none`（初回 `cargo build` で同期されます）
- QEMU: `qemu-system-x86_64`

初回だけ `rust-src` が無いと `bootloader` のビルドが失敗します。 toolchain ファイルに含めていますが、手動なら:

```bash
rustup component add rust-src llvm-tools --toolchain nightly
rustup target add x86_64-unknown-none --toolchain nightly
```

## ビルド・実行

```bash
cd /media/sasaki/aiueo/ai_coding_ws/RoboNux/kernel
cargo build
cargo run -- bios    # レガシー BIOS ブートで QEMU
# cargo run -- uefi  # UEFI（OVMF を取得して実行）
```

シリアルにカーネルからのメッセージが出て、`isa-debug-exit` で終了ステータス 0 なら成功です。

## 構成

| クレート | 役割 |
|----------|------|
| `rk_boot_kernel` | `#![no_std]` カーネル本体 |
| `rk_boot` | ディスクイメージ生成 + QEMU 起動（ホスト向け `std`） |

ユーザランドの `robonux/`（監督ランタイム）とは別レイヤーです。将来ここでカーネルを育て、上に RoboNux を載せる想定です。
