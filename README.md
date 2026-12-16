# RoboNux (MVP)

## 🎮 Playground（ブラウザで遊ぶ）

**https://rsasaki0109.github.io/RoboNux/** — インストール不要。ブラウザ内で RoboNux の CLI（`init` / `start` / `status` / `task` / `logs` / `events` / `reload` …）と監督ランタイムの挙動（`restart_policy` など）をシミュレートし、lidar / localization / planner / motor タスクで動くロボットを操作できます。ソースは `docs/index.html`（依存なしの単一 HTML）で、`main` への push 時に `.github/workflows/pages.yml` が GitHub Pages へデプロイします。ローカルでは `docs/index.html` をブラウザで開くだけで動きます。

### ⚖ 比較シナリオ（ブラウザ）

Playground の「比較」ボタン（または `compare`）で、**走行中に lidar ドライバがハング（プロセスは生きているがデータが止まる）→ 人が進路に入る** というシナリオを、プロセスの生死だけを見る監視（baseline）と RoboNux の安全監督で比べられます。シミュレーション上は baseline が lidar なしで約 3.5m 走って人と衝突し、RoboNux は約 0.3 秒で motor を安全停止します。実装と実測は次の節を見てください。

## 🛡 安全監督（safety supervision）

ROS 2 launch の `respawn` のようなプロセス監視は、**プロセスが生きていれば `running`** と判断します。ドライバがハングしてデータだけ止まっても気づきません。RoboNux はタスクの出力（ログ）の途絶えを検知し、依存するタスクを**プロセスを生かしたまま**安全停止し、復帰したら自動で再開します。

```yaml
tasks:
  - name: lidar
    cmd: ["./lidar_driver"]
    restart_policy: on-failure
    max_restarts: 3
    restart_delay_ms: 500
    heartbeat_ms: 300          # ログが 300ms 増えなければ stale
    on_stall: restart          # stale なら再起動（max_restarts に数える）
  - name: motor
    cmd: ["./motor_ctrl"]
    requires: [lidar, localization]
    on_requires_lost: safe_stop   # 依存先が不健全になったら SIGUSR1、復帰したら SIGUSR2
```

| キー | 意味 |
|---|---|
| `heartbeat_ms` | タスクのログ（stdout/stderr）がこの時間増えなければ `stale`。タスク側の変更は不要です（定期的に何か出力していれば良い） |
| `on_stall` | `restart`（stale なタスクを再起動。`heartbeat_ms` と `max_restarts > 0` が必要）/ `none`（既定） |
| `requires` | このタスクが動くために**健全**（起動中・hold されていない・stale でない）であるべきタスク。存在しない名前と循環依存は `validate` で弾きます |
| `on_requires_lost` | `safe_stop`（既定。シグナルを送りプロセスは残す）/ `stop`（停止し、復帰時に起動し直す） |
| `safe_stop_signal` / `resume_signal` | 既定は `SIGUSR1` / `SIGUSR2`。シグナルを処理しないプログラムには `SIGSTOP` / `SIGCONT` を使ってください（`SIGUSR1` の既定動作はプロセス終了です） |

`status` / `task list` には `stale`（ハング検知中）と `held`（依存先待ちで停止中）が表示され、`events` には `task_stale` / `requires_lost` / `requires_restored` / `task_recovered` などが記録されます。

**実測**（`robonux/examples/safety/compare.sh`、4 コア Linux、各 5 回）:

| | ハング中の lidar status | motor | 
|---|---|---|
| baseline（`baseline.yaml`、安全キーなし） | `running` | 止まらない（約 2.8 秒の計測中ずっと走行指令を出し続けた） |
| RoboNux（`config.yaml`） | `stale` → 再起動 | ハングから **314–324ms** で `SAFE_STOP`、lidar が再起動して **881–891ms** で `RESUME`（同じプロセスのまま） |

`heartbeat_ms: 300` に対して検知の遅れは 20ms 程度です。統合テストは `robonux/tests/safety.rs` にあります。

試し方:

```bash
cargo build --release --manifest-path robonux/Cargo.toml
robonux/examples/safety/compare.sh
```

注意: タスクは `robonux start` を実行したディレクトリで起動されます（`--cwd` の場所ではありません）。

開発の優先順位・カーネル路線・やらないことは **`PLAN.md`** にまとめています。

RoboNuxは、Linux上で「タスク」を管理単位として実行・停止・状態確認・ログ収集を行う、ロボティクス向けの軽量な実行基盤です。

**「RoboNux OS」とは** — Linux **カーネルを置き換えるものではなく**、カーネルの上に載せる **ロボット向けの最小ユーザランド（ディストロ／イメージ）** を指す構想です。中核にはこの監督ランタイムを置き、ブート直後からセンサ・推論・通信などのプロセス群を安定して載せることを目的にします。個々のノード実装や ROS の代替そのものではありません。

詳細な組み立て手順の入口は `/media/sasaki/aiueo/ai_coding_ws/RoboNux/contrib/robonux-os/README.md` にあります。

## Build

```bash
cargo build --release --manifest-path robonux/Cargo.toml
mkdir -p bin
cp robonux/target/release/robonux ./bin/robonux
```

## Quickstart (MVP)

```bash
./bin/robonux init
./bin/robonux start -d config.yaml
```

別端末で：

```bash
./bin/robonux status
./bin/robonux status --json
./bin/robonux logs lidar -n 200
./bin/robonux task list
./bin/robonux task stop --all
./bin/robonux task start --all
./bin/robonux task restart lidar
./bin/robonux validate config.yaml
./bin/robonux reload
./bin/robonux reload --start-new
./bin/robonux version
./bin/robonux stop
```

## Config

YAML/JSONのどちらも読み込みます。

```yaml
grace_ms: 5000
tasks:
  - name: lidar
    cmd: ./lidar_driver
  - name: localization
    cmd: "./localizer --foo bar"
```

## Runtime directory

カレントディレクトリ配下に`.robonux/`を作り、ソケット・PID・ログを保存します。

## systemd で常駐させる例

`start -d` は親プロセスがすぐ終わるため、`Type=simple` のユニットと相性が悪いです。**フォアグラウンドの `start` を systemd が抱える**形が分かりやすいです（バイナリの実装も `--cwd` の引き継ぎが明確）。

`/etc/systemd/system/robonux.service` の例（パスは環境に合わせて変えてください）:

```ini
[Unit]
Description=RoboNux supervisor
After=network.target

[Service]
User=robonux
Group=robonux
WorkingDirectory=/srv/myproject
ExecStart=/usr/local/bin/robonux start config.yaml
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

前提:

- `WorkingDirectory` をワークスペース（`.robonux/` を置くディレクトリ）にする。
- `config.yaml` は **ワークスペース直下の相対パス**でも **絶対パス**でも可（監督側ではワークスペース根を基準に解決します）。
- `User`/`Group` は、そのワークスペースとログ・PID・ソケットを書き込めるアカウントにする。

有効化の例:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now robonux.service
```

CLI から操作するときは **監督と同じユーザー**で叩くか、`sudo -u robonux ...` のようにユーザーを揃えます（下記「Unix ソケットと権限」）。

## Unix ソケットと権限

**確認済み事実（現行 MVP のコード）**

- IPC 用 Unix ドメインソケットのパスは **`<workspace>/.robonux/robonux.sock`** です（`/media/sasaki/aiueo/ai_coding_ws/RoboNux/robonux/src/runtime.rs` の `Paths::default_in` がこのパスを組み立てています）。
- ソケットは `UnixListener::bind` で作るだけで、**bind 後の `chmod` は実装していません**（`/media/sasaki/aiueo/ai_coding_ws/RoboNux/robonux/src/ipc.rs`）。そのため実効モードは **プロセスの umask** と OS の既定に依存します。
- 典型的には、**監督プロセスを実行しているユーザー**がソケットの所有者になり、別ユーザーから `status` / `stop` などを叩くと **接続に失敗**します（環境によってエラー文言は異なります）。

**運用上の推奨**

- もっとも単純なのは、**監督と CLI を同一ユーザー**にすることです。
- systemd で `User=` を切る場合、そのユーザーで `init` / `start` / `stop` を揃えるか、`sudo -u <user> /path/to/robonux ...` で統一します。
- **複数ユーザーから同じソケットを共有したい**場合は、専用 Unix グループ、`UMask=`（`systemd.exec(5)`）、`.robonux` ディレクトリのグループ所有関係などを組み合わせる必要があります。現状バイナリ側でソケットモードを固定していないため、要件を決めたうえで **umask / ディレクトリ ACL / 将来の明示 chmod 機能**のいずれかで揃えるのが安全です（ここから先は環境ポリシー依存のため、リポジトリ単体では断定しません）。

## Notes

- `start -d`はバックグラウンド常駐（デーモン）で監督プロセスを起動します。`status/stop`はUnixソケット経由で動作します。
- `grace_ms`は停止時の猶予時間（SIGTERM→待機→SIGKILL）です。
- `status`は**設定上の全タスク**を表示します（監督が落ちていても`.robonux/run/config.path`から設定を再読込して表示）。
- 監督プロセスは`.robonux/run/supervisor.json`にPIDを保存します。ソケットが消えても`stop`はこれを使って停止を試みます。
- 既に監督が動いている状態で`start`すると失敗します（二重起動防止）。
- 監督イベントログは`.robonux/logs/supervisor.log`に出ます（start/stop/restart/exit/restart scheduled 等）。
- `.robonux/logs/supervisor.log`はJSON Lines（1行=1JSON）です。`./bin/robonux logs supervisor`で末尾確認できます。
- `./bin/robonux events`でJSONLをフィルタできます（例：`--task lidar` / `--event ipc_task_restart` / `--since 10m`）。
- どのディレクトリからでも操作したい場合は `--cwd <workspace>` を付けます（例：`./bin/robonux --cwd /path/to/proj status`）。`start -d` も同様に、常駐プロセス側へ `--cwd` が引き継がれます。
- `./bin/robonux validate --strict config.yaml` は警告相当（実行ファイル不在など）もエラーにします。

## Reload (hot reload)

監督を落とさずに、`.robonux/run/config.path` が指す設定ファイルを読み直して反映します。

- **削除されたタスク**は停止します
- **定義が変わったタスク**は、**稼働中なら**再起動します（停止中のままなら自動起動しません）
- **追加されたタスク**は、通常の `reload` では**自動起動しません**（後から `reload --start-new` で起動できます）
- `reload --start-new` は「前回の `reload`（`--start-new` なし）で追加され、まだ起動していないタスク」も起動対象にします
- 反映内容は `.robonux/logs/supervisor.log` の `ipc_reload` / `ipc_reload_done` で追えます（`ipc_reload_done` に `added_tasks` / `pending_start_new_len` などが出ます）

## Restart policy (minimal)

タスク単位で最小の自動復帰ができます（決定論寄り：固定回数・固定間隔）。

```yaml
tasks:
  - name: flakey
    cmd: ["bash", "-lc", "echo flakey start; exit 1"]
    restart_policy: on-failure # never | on-failure | always
    max_restarts: 2
    restart_delay_ms: 200
```

`on-failure` / `always` を使う場合は `max_restarts` は **1以上** が必要です（上限付きの再起動）。

