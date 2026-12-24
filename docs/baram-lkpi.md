# baram-lkpi — LinuxKPI 方式の互換シム層

`crates/baram-lkpi` は、Linux カーネル向けに書かれたドライバに近い発想・API 名で
ドライバを書けるようにするための **最小互換シム層** です。BaramOS 本体（`baram-core` /
`baram-boot` など）には依存せず、独立したクレートとして `no_std` + `alloc` で動きます。

- クレート: `crates/baram-lkpi`
- C ABI: すべての公開入口は `baram_lkpi_*` として `#[no_mangle] extern "C"` でエクスポート
- ライセンス: リポジトリ本体と同じ Apache-2.0

## 1. 目的と設計方針

| 方針 | 内容 |
| --- | --- |
| 独立クレート | `baram-lkpi` は他の BaramOS クレートに依存しない。`core` + `alloc` のみ。 |
| ホスト検証可能 | UEFI 実機/QEMU なしで、ホスト（x86_64 musl）の `cargo test` が通る。 |
| C ABI 安定面 | C ドライバからも Rust ドライバからも同じ `#[repr(C)]` 構造体・コールバックを使う。 |
| 安全解放 | `kfree` / `iounmap` / `dma_free_coherent` はレジストリ照合し、二重解放・未知ポインタをメモリに触れず拒否。 |
| 実行時フック | 実際のハードウェア接続点（ioremap、DMA、PCI config、printk 出力）は関数ポインタで差し替え可能。 |

## 2. モジュール構成

| モジュール | 提供するもの | 主な API |
| --- | --- | --- |
| `mem` | アロケータ | `kmalloc` `kzalloc` `kmalloc_array` `krealloc` `kfree` `ksize` `kstrdup` `stats` |
| `log` | printk とログリング | `printk_str` `printk` `register_printk_hook` `log_line` `log_snapshot`、`lkpi_printk!` マクロ |
| `sync` | スピンロック / ミューテックス | `SpinLock<T>` `Mutex<T>`、C 用 `RawSpinLock` / `RawMutex` |
| `mmio` | ioremap と MMIO | `ioremap` `iounmap` `ioread{8,16,32,64}` `iowrite{8,16,32,64}` `readl` `writel` `register_ioremap_hook` |
| `dma` | コヒーレント DMA | `dma_alloc_coherent` `dma_free_coherent` `register_dma_ops` `dma_live_count` |
| `pci` | PCI レジストリ | `PciDevice` `PciDeviceId` `PciDriver` `add_device` `remove_device` `register_driver` `unregister_driver` `pci_find_device` `register_config_ops` `pci_read_config32` |
| `timer` | タイマーリスト | `Timer` `timer_init` `timer_set` `timer_cancel` `timer_del` `timer_tick(now_ns)` |
| `workqueue` | 遅延ワーク | `Work` `init_work` `schedule_work` `cancel_work` `run_pending_work` |
| `net` | `net_device` / `sk_buff` | `SkBuff::alloc/put_data/push/pull/reserve`、`NetDevice`、`register_netdev` `dev_queue_xmit` `netif_rx` `net_rx_pop` `create_loopback` |
| `drm` | 2D フレームバッファ / Blit 記述子 | `DrmFbDesc` `DrmBlitDesc` `DrmDevice`、`register_device` `drm_register_fb` `drm_submit_blit` `drm_take_blit` |
| `http` | HTTP/1.1 コーデック + ループバック | `HttpRequest` `HttpResponse` `parse_request` `parse_response` `build_response` `http_roundtrip` `http_loopback_get`、`https_get`（未対応を明示） |
| `cabi` | C ABI エクスポート | `baram_lkpi_*` 約 55 シンボル（下記） |

### 2.1 kmalloc のサイズ記録と安全解放

```
[ 16-byte aligned header: magic u64 | size usize ][ user data ... ]
```

- グローバルな `LIVE: SpinLock<Vec<LiveRecord{ptr,size}>>` に全ライブブロックを登録。
- `kfree(ptr)`:
  1. `null` は Linux 同様 no-op で成功。
  2. レジストリに無いポインタ（二重解放・スタックポインタ・破損ポインタ）は
     **メモリに一切触れず** `false` を返し、`printk` に出して `invalid_frees` を加算。
  3. ヘッダ magic を確認してから `dealloc`。
- `stats()` で `allocations / frees / live_bytes / peak_bytes / live_blocks / invalid_frees` を取得可能。

### 2.2 PCI の probe 呼び出し順

`pci_register_driver()` は登録済みデバイスを ID テーブル（vendor/device、または class+mask）で
照合し、一致すればレジストリロックを **外してから** `probe(dev)` を呼びます（probe 内から
`pci_find_device` 等を呼んでもデッドロックしない）。逆順（デバイス追加 → ドライバ登録）でも
同じ照合が走ります。probe が負の errno を返した場合は `probe_status` に記録し、`driver_name` は未束縛のままです。

### 2.3 DRM 2D 記述子

- `DrmFbDesc { addr, width, height, stride, format }`（`XRGB8888` / `ARGB8888` のみ）
- `DrmBlitDesc { src, dst, src_x/src_y, dst_x/dst_y, width, height, op, color }`
- `op`: `DRM_BLIT_COPY` / `DRM_BLIT_FILL` / `DRM_BLIT_ALPHA_BLEND`
- 境界・ストライド・書式を検証し、キューに登録。`DrmDevice::software_blit` が立っているときだけ
  CPU で実行（テスト・初期 bring-up 用）。実ドライバは HW に消費させ `drm_take_blit` で取り出す。

### 2.4 net / sk_buff / HTTP ループバック

- `SkBuff` は headroom 付きの線形バッファ（`reserve` / `put_data` / `push` / `pull`）。
- `dev_queue_xmit()` は Linux と同様に skb の所有権をドライバ (`xmit`) に移します。
- `create_loopback()` は `xmit` で同じバッファを `netif_rx()` に戻し、rx キューから `net_rx_pop()` で取り出せます。
- `http_roundtrip(dev, &request, handler)` はループバック上で
  「HTTP リクエスト生成 → sk_buff → 送信 → 受信 → パース → handler がレスポンス生成 →
  送信 → 受信 → レスポンスパース」の往復を行います。TCP/IP は未実装のため、
  実 NIC に載せる場合は同じバイト列を TCP に乗せるだけです。

## 3. C ABI 一覧（`cabi` モジュール）

```
memory : baram_lkpi_kmalloc kzalloc kfree krealloc ksize mem_stats
log    : baram_lkpi_printk register_printk_hook
sync   : baram_lkpi_spinlock_init spin_lock spin_unlock mutex_init mutex_lock mutex_unlock
mmio   : baram_lkpi_ioremap iounmap ioread8 ioread16 ioread32 iowrite8 iowrite16 iowrite32
dma    : baram_lkpi_dma_alloc_coherent dma_free_coherent
pci    : baram_lkpi_pci_register_driver pci_unregister_driver pci_add_device pci_remove_device
         pci_enable_device pci_read_config32 pci_write_config32 pci_device_count
timer  : baram_lkpi_timer_init timer_set timer_cancel timer_tick
work   : baram_lkpi_work_init schedule_work run_pending_work
net    : baram_lkpi_skb_alloc skb_put_data skb_len skb_data skb_free
         netdev_register netdev_loopback netdev_unregister netdev_xmit net_rx_pop netdev_count
drm    : baram_lkpi_drm_register_device drm_unregister_device drm_register_fb
         drm_submit_blit drm_take_blit drm_queued_blits drm_device_count
```

すべて `#[repr(C)]` の型（`PciDevice` `PciDriver` `PciDeviceId` `Timer` `Work` `RawSpinLock`
`RawMutex` `DrmDevice` `DrmFbDesc` `DrmBlitDesc` など）を共有します。`cabi::keep_all_cabi_symbols_linked()`
を呼ぶと全シンボルがリンクに残るため、C オブジェクトだけが参照する構成でも検証できます。

## 4. GPL 境界ポリシー

1. **Linux のソース・ヘッダ・派生物を一切含めない。** `baram-lkpi` は Linux カーネルの
   公開ドキュメントに書かれた API の *名前と意味*（kmalloc、pci_register_driver、sk_buff の
   head/tail 操作、dma_alloc_coherent など）を、ゼロから書いた独立実装で提供します。
   コピーしたコード、インクルードした Linux ヘッダ、機械翻訳・置換による派生物はありません。
2. **シム層自体は Apache-2.0。** リポジトリ本体と同じライセンスで、GPL に触れません。
3. **ドライバは別単位。** 将来 Linux 由来の GPL ドライバ（e1000、iwlwifi、i915 など）を
   持ち込む場合は、別クレート/別モジュールとして GPL-2.0 表記を維持し、`baram-lkpi` の
   公開 API（C ABI）越しにのみ結合します。シム層とドライバの間は関数呼び出し境界のみで、
   シム側に GPL コードを混ぜません。
4. **名前は互換のための識別子。** `kmalloc` 等の API 名は互換性のための事実的なインターフェース名であり、
   実装は本リポジトリのオリジナルです。

## 5. ドライバ接続手順（e1000 → WiFi → DRM）

### Step 1: e1000（有線 NIC、最初のターゲット）
1. UEFI 側で PCI 列挙（`pci_add_device`）と config space アクセス（`register_config_ops` に
   ECAM/legacy CF8-CFC アクセスを実装）を用意する。
2. e1000 ドライバ（最初は自作の最小実装）を `PciDriver` として登録する:
   - `id_table`: `vendor_device(0x8086, 0x100E, ..)` 等
   - `probe`: `pci_enable_device` → BAR を `ioremap`（`mmio::ioremap`）→ `dma_alloc_coherent` で
     RX/TX リング確保 → `register_netdev(NetDevice { xmit: Some(e1000_xmit), .. })`
   - `xmit`: `SkBuff` を受け取り、TX ディスクリプタに DMA アドレスを書いてドアベル（`writel`）
   - RX: 割り込みまたはポーリングで `SkBuff::alloc` → フレームコピー → `netif_rx(dev, skb)`
3. 割り込みは `timer_tick` / `run_pending_work` のポーリングループにフックし、下半分を
   `schedule_work` で遅延させる。
4. テスト: `tests/driver_probe.rs` と同じ流れ（register driver → probe → kmalloc → skb → drm）を
   実ハードウェアの config ops モックで通してから実機へ。

### Step 2: WiFi（e1000 の net_device / sk_buff 再利用）
- 802.11 フレームも `SkBuff` に載せ、`NetDevice` の `xmit` をファームウェア/CMD キューへ。
- ファームウェアロードは VFS / `dma_alloc_coherent` / `ioremap` を再利用。
- WPA 等の暗号は別レイヤとして `baram-lkpi` の外に置く（シム層に暗号実装を持ち込まない）。

### Step 3: DRM 2D（KMS/GPU）
- モード設定後に `DrmDevice` を登録（`software_blit: false`）。
- スキャンアウトは `drm_register_fb(dev, DrmFbDesc { addr: framebuffer_phys, .. })`。
- コンポジタからの矩形転送は `DrmBlitDesc`（COPY / FILL / ALPHA_BLEND）を `drm_submit_blit` へ。
- BaramOS の `LayerSystem` の `composit_rect` / `fill_rect` / `composit_rect_alpha` が対応。
- 実機 bring-up 中は `software_blit: true` で同じ記述子を CPU 実行して見た目を確認できる。

## 6. HTTP / HTTPS の現状

| 項目 | 状態 | 根拠 |
| --- | --- | --- |
| HTTP/1.1 リクエスト/レスポンスのエンコード・デコード | 実装済み・ホストテスト済み | `http` モジュールの unit test |
| ループバック netdev 上の HTTP GET 往復 | 実装済み・テスト済み | `loopback_http_get_end_to_end` |
| 実 NIC / TCP / IP / ARP | **未実装** | BaramOS にネットワークスタック・NIC ドライバが存在しない（コードベース全体を確認） |
| TLS / HTTPS | **未実装** | `https_get()` は `HttpError::TlsUnsupported` を返す。`tls_status()` 参照 |
| QEMU 実機起動テスト | サンドボックスに `qemu-system-x86_64` が無く未実施 | `cargo check` と release リンク（`bootaa64.efi` 生成）まで確認 |

HTTPS を実現するには (1) `baram-lkpi` の上に TCP スタック、(2) TLS 1.2/1.3 レコード層
（X25519 / AES-GCM / SHA-256 などの暗号）、(3) 証明書検証、の 3 つが必要です。
シム層は暗号実装を含めず、ドライバ/プロトコル層側に置く方針です。

## 7. ホストテストの実行方法

ホストは `x86_64-unknown-linux-musl` 想定（リンカは rust-lld）。リポジトリの
`[profile.dev] panic = "immediate-abort"` はホストテストと競合するため、テスト時のみ
`--config` で unwind に上書きします。

```sh
# baram-lkpi の unit + C ABI + driver probe テスト
cargo +nightly test --config 'profile.dev.panic="unwind"' --config 'profile.test.panic="unwind"' \
  -p baram-lkpi --target x86_64-unknown-linux-musl

# コンポジタの正しさテスト（baram-core）
cargo +nightly test --config 'profile.dev.panic="unwind"' --config 'profile.test.panic="unwind"' \
  -p baram-core --no-default-features --target x86_64-unknown-linux-musl --lib

# UI ベンチ（Before/After 比較用）
RUSTFLAGS="-C target-feature=+avx2" cargo +nightly run --release \
  --config 'profile.release.panic="unwind"' --config 'profile.dev.panic="unwind"' \
  -p baram-core --no-default-features --example layer_bench --target x86_64-unknown-linux-musl
```

> **注意（x86_64-unknown-uefi の AVX2）**
> `x86_64-unknown-uefi` のターゲット仕様は `-mmx,-sse,+soft-float` で、SSE/AVX が無効・
> soft-float ABI です。そのため `#[target_feature(enable = "avx2")]` は受け付けられず、
> 無条件に AVX2 イントリンジックを書くと**極端に遅い未インライン化コード**になります。
> 本クレートの周辺（`baram-core` / `baram-graphics`）の AVX2 経路は
> `target_feature = "avx2"` のコンパイル時ゲートの内側にだけ置き、デフォルトビルドでは
> スカラー経路を使います。AVX2 を有効にするには AVX2 を保証できる CPU 向けに
> `RUSTFLAGS="-C target-feature=+avx2"` でビルドしてください。

## 8. 検証済みのテスト

- `baram-lkpi` unit test 28 件（mem / log / sync / mmio / dma / pci / timer / workqueue / net / drm / http）
- `tests/driver_probe.rs` 2 件:
  - `pci_register_driver` → probe → `kmalloc` → `sk_buff` alloc/fill/free → `drm` FILL 記述子登録 → remove
  - デバイス先行登録 → ドライバ後登録でも class id で probe される
- `tests/c_abi.rs` 1 件: `extern "C"` 宣言のみで C モックドライバを駆動（全シンボルのリンク確認込み）
- `baram-core` unit test 6 件: AVX2 経路とスカラー経路の画素一致、透過スキップ、丸角クリップ、影アルファ
