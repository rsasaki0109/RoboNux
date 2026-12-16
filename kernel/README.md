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

フェーズ C（ページング）:

- IDT を読み込み、ブレークポイント / ページフォルト / ダブルフォルトのハンドラを登録（`int3` が戻ってくることを確認）
- ブートローダの PML4 を自前のフレームにコピーして **CR3 を自前の PML4 に切り替え**
- 上位半分（カーネル空間）の空き PML4 スロットに、自前のフレームアロケータで L3/L2/L1 を作ってテスト用ページをマップし、仮想アドレス経由の書き込みが物理フレームに見えることを確認。各アドレスのページテーブルの辿り方もシリアルに出力
- **デマンドページング**: 未マップのページに触る → #PF ハンドラがフレームを割り当ててマップ → 命令を再実行（4 ページで各 1 回だけフォルト）
- **読み取り専用ページ**: 読みは通り、書き込みは保護違反の #PF → ハンドラが書き込み可に変更して再実行
- **ガードページ**: 最後に未マップのガードページに書き込み、期待どおり #PF になれば `PHASE C OK` で終了。想定外のフォルトは `UNEXPECTED PAGE FAULT` で exit 1、トリプルフォルトは `-no-reboot` により再起動せず exit 2

```
cr3: switched from bootloader PML4 0x10e6000 to our PML4 0x41000
page walk:
  kernel code    0x00000100000078b0: L4[2] -> L3[0] -> L2[0] -> L1[7] => phys 0x10068b0 (4KiB page, ro)
  phys window    0x0000028000042000: L4[5] -> L3[0] -> L2[0] => phys 0x42000 (2MiB page, rw)
  test rw page   0xffff800000000000: L4[256] -> L3[0] -> L2[0] -> L1[0] => phys 0x42000 (4KiB page, rw)
  guard page     0xffff800000001000: L4[256] -> L3[0] -> L2[0] -> L1[1] -> not present
demand paging: 4 faults -> 4 pages mapped on first touch, data verified
read-only page: write raised a protection-violation fault, handler made it writable, write retried
guard page fault as expected: addr=0xffff800000001000 code=PageFaultErrorCode(CAUSED_BY_WRITE) ...
PHASE C OK
```

注意: カーネル本体はブートローダの配置のまま下位半分（`0x100_0000_0000` 付近）で動いています。上位半分への移動は未着手です。

## 構成

| クレート | 役割 |
|----------|------|
| `rk_boot_kernel` | `#![no_std]` カーネル本体 |
| `rk_boot` | ディスクイメージ生成 + QEMU 起動（ホスト向け `std`） |

ユーザランドの `robonux/`（監督ランタイム）とは別レイヤーです。将来ここでカーネルを育て、上に RoboNux を載せる想定です。
