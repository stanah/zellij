# KGP (Kitty Graphics Protocol) 実装ステータス

## 概要

Zellij に KGP サポートを追加する作業。Proxy-Translation モデルにより、
子プロセスからの KGP コマンドをサーバー側でインターセプトし、
外部ターミナルに再送出する。

## 実装フェーズと進捗

| Phase | 内容 | 状態 | コミット |
|-------|------|------|----------|
| 0 | 中間チャンク転送バグ修正 | **完了** | 92214e82 |
| 1 | サーバー側画像データ蓄積 | **完了** | 92214e82 |
| 2 | スクロール同期 (viewport diff) | **完了** | 92214e82 |
| 3 | Floating pane occlusion | **完了** | 92214e82 |
| 4 | Resource resolution (t=f, t=t, t=s → t=d) | **完了** | 92214e82 |
| 5 | Query response refinement (a=q) | **完了** | 92214e82 |

## 未解決の問題: kittage タイムアウトエラー

### 症状

tdf (terminal PDF viewer, kittage crate 使用) で画像表示時にエラー:

```
Couldn't transfer image to the terminal:
  Couldn't read input after transmitting: deadline has elapsed
```

画像自体は**表示される**。エラーは kittage がレスポンスを読み取れないことで発生。

### 調査済み事項

#### 1. レスポンス生成: 正常

ログ確認済み。最終チャンク受信後に `\x1b_Gi=1;OK\x1b\\` が正しく生成される。

```
KGP: sending response to PTY (14 bytes): "\x1b_Gi=1;OK\x1b\\"
```

#### 2. レスポンス配送 (Zellij 内部): 正常

統合テスト (`kgp_multi_chunk_transfer_delivers_response_to_pty`) で
`handle_pty_bytes` → `drain_messages_to_pty` → `PtyWriteInstruction::Write`
の全パスを検証済み。`MockPtyInstructionBus` でレスポンスがキャプチャされる。

#### 3. 問題の推定箇所: PTY write → crossterm EventStream

`PtyWriteInstruction::Write` 以降のパスは:

```
PtyWriteInstruction::Write(bytes, terminal_id)
  → os_input.write_to_tty_stdin(terminal_id, &bytes)   // unistd::write(fd, buf)
  → os_input.tcdrain(terminal_id)                       // flush
  → [OS PTY layer]
  → 子プロセスの stdin
  → crossterm EventStream (tdf/kittage が使用)
  → kittage::read_esc_delimited_str_with_timeout (1秒タイムアウト)
```

### kittage のレスポンス読み取り方法

kittage v0.1.1 は `crossterm-tokio` feature を使用:

- `AsyncInputReader` trait を `&mut EventStream` に実装
- `read_esc_delimited_str_with_timeout` で ESC 区切り文字列を読み取り
- crossterm の `Event::Key` / `Event::Paste` から文字を蓄積
- 1秒のタイムアウト (`tokio::time::timeout`)

**重要**: crossterm は APC sequence (`\x1b_G...`) を専用イベントとしてパースしない。
個別の Key イベントとして返されるはず（`\x1b` → ESC key, `_` → char, ...）。

### 次の作業者がやるべきこと

#### Step 1: デバッグログで実際の動作を確認

デバッグログが `grid.rs` と `terminal_pane.rs` に追加済み（`log::error!`）。

```bash
# ビルド
cargo build

# Zellij を起動してログを確認（macOS の場合）
# ログの場所: /var/folders/.../.../T/zellij-<uid>/zellij-log/zellij.log
# 以下で確認:
tail -f $(find /var/folders -name "zellij.log" 2>/dev/null | head -1)
```

確認ポイント:
1. `KGP: received payload ... a=... q=... m=...` — 最初のチャンクの `q=` 値は何か？
2. `KGP: sending response to PTY ...` — レスポンスが生成されているか？
3. `KGP drain_messages_to_pty: draining N messages` — drain が呼ばれているか？

#### Step 2: 考えられる原因の切り分け

| 仮説 | 確認方法 |
|------|----------|
| kittage が q=1 を送っている | ログの最初のチャンクの q= 値を確認 |
| レスポンスが drain されていない | drain ログが出るか確認 |
| PTY write が失敗している | pty_writer.rs の non_fatal() を一時的にログ追加 |
| crossterm が APC を消費している | tdf 側で raw stdin read をテスト |
| タイミングの問題 | kittage のタイムアウトを延長してテスト |

#### Step 3: crossterm の APC ハンドリング調査

最も有力な仮説。crossterm 0.29 の内部パーサーが ESC `_` を
どう処理するか確認が必要:

- `crossterm/src/event/sys/unix/parse.rs` のパーサーを読む
- ESC `_` が未認識の場合、バイトが捨てられる可能性がある
- その場合、kittage に APC レスポンスが到達しない

#### Step 4: 代替アプローチ（crossterm が原因の場合）

crossterm がAPC をドロップする場合の回避策:
- kittage 側で raw stdin reader を使う（crossterm bypass）
- Zellij 側でレスポンス形式を変更する（APC → OSC など）
- crossterm に APC パススルーの PR を出す

## テストの実行方法

```bash
# KGP ユニットテスト (39 tests)
cargo test -p zellij-server -- kitty kgp_

# KGP 統合テスト (4 tests)
cargo test -p zellij-server -- kgp_

# 全テスト
cargo test -p zellij-server --lib

# リリースビルド
cargo build --release
```

### テスト構成

#### ユニットテスト (`zellij-server/src/panes/kitty.rs`)

| テスト名 | 内容 |
|----------|------|
| `test_apc_prescanner_*` | APC バイト列の分離 |
| `test_kgp_parse_*` | KGP ペイロードのパース |
| `test_passthrough_*` | Passthrough モードのチャンク転送 |
| `test_proxy_*` | ProxyTranslate モードの蓄積・配置 |
| `test_viewport_diff_*` | スクロール同期の diff 生成 |
| `test_add_quiet_to_payload` | q=2 挿入 |
| `test_delete_forwarding` | 削除コマンド転送 |
| `test_resolve_*` | リソース解決 (t=f, t=t) |
| `test_query_*` | クエリ応答 (a=q) |
| `test_e2e_kittage_*` | kittage 模倣の E2E |
| `test_e2e_quiet_*` | quiet 値の first-chunk 継承 |

#### 統合テスト (`zellij-server/src/tab/unit/tab_integration_tests.rs`)

| テスト名 | 内容 |
|----------|------|
| `kgp_multi_chunk_transfer_delivers_response_to_pty` | 複数チャンク転送のレスポンス配送 |
| `kgp_single_chunk_transfer_delivers_response_to_pty` | 単一チャンク転送のレスポンス配送 |
| `kgp_silent_transfer_delivers_no_response` | q=2 でレスポンス無し |
| `kgp_errors_only_multi_chunk_delivers_no_ok_response` | q=1 で OK レスポンス無し |

これらのテストは `MockPtyInstructionBus` を使い、
`handle_pty_bytes` → `PtyWriteInstruction::Write` の全パスを検証する。

## ソースファイル構成

| ファイル | 役割 |
|----------|------|
| `zellij-server/src/panes/kitty.rs` | KGP コア (ApcPreScanner, KittyImageGrid, テスト) |
| `zellij-server/src/panes/grid.rs` | Grid への KGP 統合 (`handle_kitty_graphics_payload`) |
| `zellij-server/src/panes/terminal_pane.rs` | ApcPreScanner を handle_pty_bytes に組込み |
| `zellij-server/src/panes/mod.rs` | `pub mod kitty` 追加 |
| `zellij-server/src/output/mod.rs` | KittyImageChunk のレンダリング・occlusion |
| `zellij-server/src/ui/pane_contents_and_ui.rs` | z_index パススルー |
| `zellij-server/src/tab/mod.rs` | Pane trait の render() 戻り値変更 |

## デバッグログ (一時的)

以下のファイルにデバッグ用 `log::error!` が残っている。
問題解決後に削除すること:

- `zellij-server/src/panes/grid.rs` — `handle_kitty_graphics_payload` 内
- `zellij-server/src/panes/terminal_pane.rs` — `drain_messages_to_pty` 内
