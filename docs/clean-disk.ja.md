# disk cleanup運用

`cargo run -- clean-disk`は、プロジェクト名をdotfilesへ列挙せず、設定した開発rootとCodex managed
worktree rootを1回だけ走査します。daemon、常駐監視、controllerの自動停止は行いません。

## 判定

- `.codex-trash`直下のentryは、tree全体の最新mtimeから3日経過し、対応repositoryまたはtrashを使用中の
  processがなければ`y/N`で確認します。退避データは自動削除しません。
- `Cargo.toml`直下の`target`は、tree全体の最新mtimeから30日経過し、repositoryを使用中のprocessが
  なければ自動削除します。削除後の初回buildでは再コンパイルが発生します。
- Codex root内では外部出力先の`target`も探索し、既定1日で自動削除候補にします。
  `codex_build_cache_retention_days`で変更できます。Git repository内ではignoredかつtracked fileを
  含まないことを探索時・削除直前の双方で確認し、sourceやworktree本体は削除しません。
- Codex root内の旧`.preserved`、`.artifact-backups`、`.codex-trash-*`の直下entryは
  trashと同じ保持期間・確認付きの候補になります。退避データの自動削除はしません。
- open中のpath、最近更新されたpath、走査上限超過、filesystem境界、特殊file、検証中に内容が変わった
  pathは削除しません。active判定は`y`でも上書きできません。
- 候補内の特殊fileやGit状態の取得失敗は`RetainUnverifiable`としてその候補を保持し、
  他の候補の探索は続けます。rootそのものを読めない場合は停止します。
- root配下で権限不足により読めないdirectory（別user所有のVM領域など）は`RetainUnreadable`として表示し、
  その配下を探索・削除せずに他の探索を続けます。権限以外の読取失敗は従来どおり停止します。
- 探索entry数の上限を超えたrootは`SkipScanRoot`として表示し、途中までに見つけた候補も含めて
  そのrootでは何も削除しません。他のrootの処理は続けます。
- symlinkは辿りません。削除直前にdevice、inode、entry数、割当byte、最新mtimeを再検証します。
- 削除候補がある場合、open pathの確認は非root実行でも`sudo lsof`を使用します。認証できない場合や、走査対象と
  重なるfilesystemを`lsof`が確認できない場合はfail closedで停止し、削除しません。
- 全processの`lsof -nP -F0n`出力は順次処理し、使用中の候補scopeだけを保持します。
  候補外pathや重複pathが8MiBを超えても観測を続けます。入力総量256MiB・field長64KiB・30秒の
  上限、未終端field、command失敗、warningの検査で不完全と判定した場合は削除しません。
  初回と削除直前の2回の観測を行い、全processを対象にする条件は変わりません。

共有設定は`.config/clean-disk.json`で、`scan_roots`の既定値は空です。ホスト固有のrootは
現在accountのhomeと一致する`HOME`配下の`~/.config/clean-disk.local.json`へ保存します。
このfileはsetupの配布対象外で、再setupでも変更しません。repository内に置く場合もGitのignore対象です。

```json
{
  "schema_version": 1,
  "scan_roots": ["/absolute/path/to/development"]
}
```

`scan_roots`にはプロジェクトそのものではなく、将来のプロジェクトも配置される親directoryだけを指定します。
既定実行は`~/.config/clean-disk.json`、なければ作業directoryの`.config/clean-disk.json`を読み、
存在すれば上記homeのlocal設定で**scan roots全体だけ**を置換します。local設定がなければ共有値のまま、
空配列なら開発rootを走査しません。保持期間などは共有設定から変えません。`XDG_CONFIG_HOME`は使いません。
`--config /absolute/path/to/config.json`は従来形式の単独設定を読み、homeのlocal設定を適用しません。

local設定は現在user所有、group/world writableでない、単一hard linkの64KiB以下の通常fileに限定し、
`chmod 600 ~/.config/clean-disk.local.json`を推奨します。祖先を含むsymlink、未知field、不正JSON・schema、
相対path・`..`・重複・包含するrootは拒否し、不正なlocal設定を無視して処理を続けません。
共有設定のmanaged symlinkは引き続き利用できます。走査時のdirectory・symlink検証も維持します。

既存環境では**共有設定の更新・main同期前に**、現在有効な共有設定の`scan_roots`を上記local形式へ保存し、
所有者・権限・内容の一致を確認してください。既存local設定を上書きしたり、実ホスト値をcommitしたりしません。
共有設定を空配列へ更新してからでは旧値を復元できないため、先に移行します。

Codex worktree rootは`CODEX_HOME`または`~/.codex`から自動で追加され、開発rootが空でも従来どおり走査します。
走査root同士、またはCodex worktree rootと包含・重複する設定は拒否します。runner adapterの扱いも変わりません。

```bash
cargo run -- clean-disk --dry-run
cargo run -- clean-disk
```

非対話環境では`y/N`対象を適用しません。`--dry-run`はsudoや削除を実行せず、利用状況未確認の
inventoryだけを表示します。表示されたAutoDelete/Confirmは削除許可ではなく、実際の適用時に
全processのopen pathを確認します。sudoが使えない場合の適用は従来どおり停止します。

worktree本体の終了時削除は`codex-delivery finish`、task登録済みの`.artifacts/<task-id>`は
`finish`または`codex-worktree clean-artifacts`が担当します。Podman storageは再帰探索せず
native cleanupが必要と表示します。未登録の任意directoryを名前だけで自動削除しません。
ChatGPT desktop app所有のworktreeのsnapshotと削除はアプリに任せます。

表示するbyte数は割当blockの合計です。Btrfsの共有extentなどにより、実際の空き容量増分とは
一致しない場合があります。掃除後は`df -h`で確認してください。

## Self-hosted runner adapter

runner imageのcanonical、rollback、recovery phase、controller、VM、operation lockはプロダクトごとに契約が
異なります。共通CLIはqcow2を直接探索・削除せず、各プロダクトが所有するcleanup adapterのJSON reportだけを
検証します。

manifestはmachine-localな
`~/.config/runner-storage-cleanup/targets.d/<target-id>.json`へ配置します。dotfilesには固有ID、
repository、storage pathをcommitしません。

```json
{
  "schema_version": 1,
  "id": "<target-id>",
  "working_directory": "/absolute/path/to/repository",
  "storage_root": "/absolute/path/to/runner-storage",
  "command": {
    "program": "/usr/bin/make",
    "args": ["--no-print-directory", "runner-image-cleanup"],
    "apply_args": ["APPLY=1"]
  }
}
```

manifest directory、manifest、working directory、storage rootは現在user所有でgroup/world writableではない
通常pathに限定します。programは安全な`/usr/bin`直下のsystem executableだけを許可します。IDとfilenameは
一致が必要で、未知field、symlink、hard link、過大な入力を拒否します。安全なmanifest directoryが空の場合、
`clean-disk`はrunner cleanupをskipします。

adapterのstdoutは次のJSON契約です。監査は`applied=false`、適用は`applied=true`を返します。

```json
{
  "applied": false,
  "candidate_count": 1,
  "reclaimable_bytes": 1073741824,
  "candidates": [
    {
      "kind": "candidate-b",
      "path": "/absolute/path/to/runner-storage/base/candidate.qcow2",
      "recovery_key": "completed-recovery-key"
    }
  ]
}
```

候補pathは登録したstorage root内だけを許可します。`clean-disk`はrunner候補を自動削除せず`y/N`で確認し、
adapterを監査、適用、再監査の順で実行します。adapterは適用直前にもcontroller停止、busy/provisioning=0、
VM reconcile、runtime canonical、recovery phase、operation lock、候補不変性をfail closedで再検証する必要が
あります。共通CLIはserviceを停止・再起動しません。

adapterだけを監査・適用する場合は次を使います。

```bash
runner-storage-cleanup audit
runner-storage-cleanup audit --target <target-id>
runner-storage-cleanup apply --target <target-id>
```
