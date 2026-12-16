# RoboNux kernel（実験）

このディレクトリは **このリポジトリ内で x86_64 の最小カーネル**をビルドするためのワークスペースです（`rust-osdev/bootloader` + `bootloader_api`）。

## 前提

- `rustup`（**日付固定の nightly**（`nightly-2026-12-16`）が `kernel/rust-toolchain.toml` で指定されます。nightly を上げるときは `cargo run -- bios` が通ることを確認してから日付を更新してください）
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

シリアルにカーネルからのメッセージが出て、`isa-debug-exit` で終了ステータス 0 なら成功です（カーネルが失敗を報告すると 1、QEMU が想定外の終わり方をすると 2）。CI（`.github/workflows/ci.yml`）でも BIOS ブートと自己テストを毎回確認しています。

現在のカーネルが行うこと（フェーズ B）:

- `BootInfo` のメモリマップを検証（start < end、整列、重なりなし）し、全領域と usable の合計をシリアルに出力
- カーネルイメージが usable 領域と重ならないことを確認
- 物理メモリ全体をマップ（`Mapping::Dynamic`）し、バンプ方式のフレームアロケータ（`memory::BumpFrameAllocator`、`x86_64` の `FrameAllocator` 実装）で 64 フレームを確保。各フレームが usable・4 KiB 整列・重複なしであることと、書き込んだパターンを読み戻せることを確認して `PHASE B OK` を出力

出力例（QEMU 既定の 128 MiB）:

```
memory map: 10 regions
  [ 0] 0x0000000000-0x000009fc00       639 KiB  usable
  ...
summary: usable 122 MiB in 3 regions (31377 frames of 4 KiB), reserved 12588405 KiB, highest 0x10000000000
kernel image: phys 0x1000000 + 763 KiB
frame allocator: 64 frames 0x1000..=0x40000 written and verified (all usable, aligned, unique)
PHASE B OK
```

## 構成

| クレート | 役割 |
|----------|------|
| `rk_boot_kernel` | `#![no_std]` カーネル本体 |
| `rk_boot` | ディスクイメージ生成 + QEMU 起動（ホスト向け `std`） |

ユーザランドの `robonux/`（監督ランタイム）とは別レイヤーです。将来ここでカーネルを育て、上に RoboNux を載せる想定です。
