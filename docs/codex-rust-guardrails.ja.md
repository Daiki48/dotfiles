# Codex guardrailのRust実装

## Pythonで実装されていた理由

従来のhookとhelperは、Python標準ライブラリだけで素早く安全規則を追加でき、単一scriptをそのまま
`$HOME`へ配置できるためPythonで実装していました。これはこのrepositoryでの実装上の選択であり、
Codexの言語要件ではありません。Codex hookの外部契約は、commandへのJSON入力、JSON出力、標準エラー、
終了code、timeoutです。[Codex Hooks公式仕様](https://learn.chatgpt.com/docs/hooks)もhookを外部commandとして
定義しており、実装言語をPythonに限定していません。`codex-worktree`と`codex-delivery`も独自CLIなので、
Python固有APIは使っていません。

## Rust版の構成

`packages/cli`をmulti-call binaryとしてrelease buildし、同じ実行fileを次の名前でprivateなregular fileへ
atomic installします。起動時は実行file名で処理を分岐します。

- `~/.codex/hooks/block-git-write`
- `~/.local/bin/codex-worktree`
- `~/.local/bin/codex-delivery`
- `~/.local/bin/codex-discussions`
- `~/.local/bin/codex-gasostudy-control-plane`

worktree manifest、delivery receipt v1〜v5の読み取り互換性と再開stateは従来の
外部契約を維持します。receipt v6とhelper CLIはlow/mediumでmain agentのself-review、high/criticalで独立review、
criticalで必要な場合だけ専門reviewを要求します。v6 receiptはprivateなmanaged stateへ保存し、PR commentへ内部監査用JSONを投稿しません。既存v5 receiptのledger証拠は進行中taskの再開時だけ読み取り専用で検証します。設定移行では旧Python hookの定義を取り除き、Rust binaryを直接実行する定義へ置き換えます。

対象別に明示承認された`emergency-ci`だけはprivate receipt v7を使い、CI実測と免除根拠を分けて保存します。
通常のv6経路、guard、taskの既定は維持します。同じmulti-call binaryの正規installerでhelperとhookをまとめて更新します。
旧版の常駐coordinatorは既存taskを増やさず終了・回収を確認し、新版で再開してから使います。
導入後はCodexを再起動して更新されたAGENTS/Skill/hookを読み込みます。

## エラー処理と停止

入力、path、schema、repository identityを検証できない場合は処理を続行せず、hookはdeny、helperは非0で
終了します。外部commandは標準出力と標準エラーを同時に回収し、それぞれ4 MiBを上限とします。deadline
または上限超過時はchildだけでなくprocess groupを停止し、`wait`で回収してからerrorを返します。Linuxでは
検証済みsystem `unshare`で外部commandごとにuser/PID namespaceを作り、namespaceのPID 1終了時に
`setsid`や環境変数解除で離脱した子孫もkernelが停止します。補助追跡のsignalはpidfdを使い、PID再利用競合を
避けます。capture readerにもnon-blocking cancelとhard deadlineを設けています。unprivileged user namespaceを
利用できないLinux、および同等のprocess tree隔離を実装していない非Linuxでは、安全な子孫停止を保証できないため
release binaryは外部commandを実行せず停止します。CIのunit test binaryだけは、namespace非対応hostでもfixtureを検証できるよう、
process group・subreaper・run markerによるtest専用fallbackを使用します。
managed file、manifest、receipt、stateは一時fileの同期とrenameを使い、途中状態を明示的に再開または拒否します。
helper（`codex-worktree`・`codex-delivery`・`codex-discussions`など）は、Git実行時にsystem/global設定と環境変数を隔離し、repository-localの外部実行・transport変更設定を検出した場合も
停止します。平文HTTPのGitHub remoteと`file`/`git`/`ext` transportを拒否し、TLS検証を固定します。SSHは
`-F /dev/null`でuser設定を隔離します。GitHub CLIは認証情報だけをprivateな一時設定へsnapshotし、
proxyや`http_unix_socket`などの既存設定を引き継ぎません。browser・editorを起動するoptionも拒否します。
`codex-discussions`の本文fileは、同じfile descriptorから読んで検査した内容をそのまま送信します。binary差分は
拡張子やGitのbinary判定だけでは一律拒否せず、Codexがstage前に実体形式、依頼scope内の用途、入手・生成経路、
構造、metadata、埋め込み・末尾data、サイズ、秘密情報を形式に適したread-only手段で検査します。画像は利用可能なら
視覚確認も行います。Codex自身がcurrent taskで生成し、入力と生成手順を追跡できるbinaryも検査を省略しません。
監査結果は「検査済みで許容」「危険を検出」「検証不能」の3段階とし、許容だけをcommit対象にします。検査可能なtext差分の秘密情報・AI帰属の確認は、binaryを許可する場合も維持します。

`PreToolUse` hookはcommandを書き換えず、許可するか理由付きで拒否するかだけを返します。拒否理由には
command本文や検出した秘密情報そのものを複製しません。検査対象は`gh`の利用、AI署名、共有履歴の保護に限り、
commandの連結やrebase・merge・conflict解消は制限しません（[GitHub運用ガイド](github-guardrails.ja.md#ローカルguardの範囲)）。

`codex-worktree`は安全境界としてglobalとrepository固有の`credential.helper`を無効化します。canonicalな
`https://github.com/<owner>/<repository>`だけは、認証情報をprivateな一時設定へsnapshotし、固定したsystem `gh`の
`auth git-credential`を1件だけ復元します。SSH、GitHub以外、不正形式やcredentialを含むURLにはHTTPS helperを
追加しません。`codex-delivery`も同じ固定済みの認証経路だけを使用します。helper用の一時GH設定は、GitHub CLIが
移行時に生成する`config.yml`を含めて所有者・mode・link数・size・名前を検証し、短いTTL後に回収します。

## 秘密ファイルの読み取り防止

エージェントが本番のtfvars・env・Terraform state・CLIの認証情報を誤って表示し、値がモデル提供元や作業ログへ渡る事故を防ぐため、
`block-git-write`はshellコマンドと、Claude Codeのfile操作tool（Read・Edit・MultiEdit・Write・NotebookEdit・Grep）を検査します。
判定は`agent_guard/secret_files.rs`にあります。

- 止めるもの：`*.tfvars`、`.env`・`*.env`・`.env.<名前>`（`example`・`development`・`local`・`test`等を除く）、鍵・証明書file、
  `secrets/`配下のうちGitで追跡されていないfile。Terraformのstate・plan、gcloud・wrangler・ghなどのCLI認証情報は、追跡の有無にかかわらず止めます。
- 値を表示するcommand：`gcloud secrets versions access`、`terraform state pull`、`terraform show -json`、`terraform output`（`-json`・`-raw`・出力名の指定）、`terraform console`。
  command置換（`$(...)`・backquote）の中や、秘密fileの名前を出力した後の`xargs`も検査します。
- 止めないもの：`ls`・`stat`・`find`（`-exec`なし）・`git status`などのmetadata確認、`terraform plan`等の`-var-file`指定、
  存在しないpath（`jq '.key'`のようなfilter）、heredoc本文やURL。
- 限界：任意のprogramやscriptからの読み取り、名前を含まない再帰検索（`grep -r`でdirectoryを指定する等）、`env -C`・`env -S`による移動や文字列実行、
  追跡済みfileへ未commitで加えた値、`[...]`を使うglob、`bash -c`の中の`xargs`へ渡した名前、Antigravityのfile読み取りtool、
  Codexのshell以外の読み取りは防げません。単一引用符内の`$(...)`も検査対象として扱うため、その文字列そのものの検索は止まります。アクセス制御の境界ではなく、事故を防ぐ柵です。秘密をローカルに常設しないことと併用してください。

## 性能と品質保証

通常経路ではPython interpreterを起動せず、release binaryを直接起動します。CIはRust unit/integration test、
release build、Ruleset契約test、`cargo fmt`、warningをerrorにする`cargo clippy`を実行します。hookのJSON・終了code・安全判断、
helperのmanifest/receipt/state互換性、timeout、出力上限、改竄時のfail-closedをtest対象とします。

ローカル更新は次で行います。

```console
cargo run -- codex
```

setupは`~/.local/bin/codex`、`~/.cargo/bin/cargo`、Rust compilerの所有者・mode・symlink target・祖先を検証し、
PATHやbuild overrideを隔離します。Codex CLIの自動npm installは行わないため、先に固定pathへ導入してください。
config、symlinkの全親component、Cargo config、legacy state、managed binary transactionをread-onlyでpreflightした後、
setup全体のdurable resume journalを開始します。`packages/cli`をbounded process runnerで`--release --locked` buildし、
managed binaryの配置先を同一hashへ更新します。途中失敗時はjournalと各file transactionを次回setupで再開します。

## GasoStudyの固定control-plane入口

今回承認された非sudo control-plane build/validateだけを、installed helperへ接続します。
対象の managed worktree とレビュー済みの40桁 source SHA を指定します。
以下のplaceholderは実際の固定値へ置換し、それぞれ独立commandで実行します。

```console
codex-gasostudy-control-plane check --repository <承認済みworktree絶対path> --source <承認済み40桁SHA>
codex-gasostudy-control-plane control-plane-build --repository <承認済みworktree絶対path> --source <承認済み40桁SHA>
codex-gasostudy-control-plane control-plane-validate --repository <承認済みworktree絶対path> --source <承認済み40桁SHA>
```

`check`はsource/task/executor/出力先を読み取り検査するだけです。実build前にはGasoStudy側で
runtime/state、resource、既存artifactの保存証拠を再照合してください。このhelperはそのbuild票全体を
代行しません。build済みartifactの全payload検査・保存・root installは別の停止境界です。

具体的なsource/task/path/executor識別情報は公開repositoryへ保存しません。
OS accountのhomeにある`.codex/control-plane-approval.json`を、同一UID所有、通常file、link数1、
group/world権限なしで配置します。設定全体のSHA256はinstalled binaryへ固定し、推測照合を避ける
ランダム256-bit nonceも設定に含めます。欠落・digest不一致・未知field・不正schemaは拒否します。
HOME/CODEX_HOME、argv、任意の設定fileから対象を切り替える入口はありません。
この設定から親リポジトリ、common Git、origin、managed worktree の親、実行器のパスと
digest、出力先を取得します。既存形式の設定はそのまま使えます。task やコミットの更新時には
同じ設定を保持し、指定先の ready manifest と該当 head の delivery receipt を使います。
receipt は通常の `codex-delivery record-review` で作成し、現行の通常形式、独立レビュー完了、
テスト成功、修正必須指摘ゼロ、対象 task・repository・head の一致を検査します。
Issue にあるレビューの要約だけでは実行できません。

helperは実行直前にUID/GID 1000、固定repository/common Git、ready manifest、
Git worktree登録、branch/HEAD/clean、executorのGit blobとcheckout bytes、固定出力先を照合します。
Gitはcredentialと継承環境を除去して読み取り専用で実行し、外部実行を持つlocal configを拒否します。
executorはSHA256検査後にsealed memfdへ固定し、7つの固定環境変数だけでBash privileged modeのstdinへ渡します。
固定executor自身のsandbox、fresh indexによるsource差替え検査、credential/認証helper隔離、timeoutは維持します。

出力は承認設定の固定directory内の`control-plane.tar.gz`だけです。build/checkは既存artifactを
上書きせず拒否します。validateは同一UIDの通常file、0600、link数1、サイズ上限を確認します。
新しい task や SHA では、その対象のレビューと receipt が必要です。実行器やホストの許可範囲を
変更する場合に、ホスト側設定とバイナリの更新を行います。
任意shell file/stdin、Git pipe、wrapper、追加argv・環境指定は許可しません。
製品artifactのJIT経路、installed Python検証4 ID、root/CD/productionのauthorityは変更しません。

導入は既存の`cargo run -- codex-guardrails`で、cleanなmanaged dotfiles taskから行います。
共有config/Skillsには触れず、hash管理されたhook/helperだけをatomic更新します。

## CIの実行環境

CIは`ubuntu-24.04`へ固定する。`ubuntu-latest`の自動更新でUbuntu 26.04へ移った際、
既存の固定system binaryの所有者・種類を確認するテストが不適合となったためであり、
本体の信頼検査やテスト項目は緩めない。imageを更新するときは、`/usr/bin`の実行fileと
祖先directoryの所有者・mode・symlinkを含む信頼契約を先に確認する。
