# Codex worktree運用ガイド

このリポジトリのCodex実装タスクは、専用コマンド `codex-worktree` で管理します。
worktreeの管理rootは、OpenAIのGit worktree運用に合わせて `$CODEX_HOME/worktrees` を
使います。`CODEX_HOME` が未設定の場合は `~/.codex` です。

## 適用範囲

実装・修正・追加・構築の依頼を実装へ進める時点で、親checkoutからworktreeを作成します。
調査、設計、レビュー、診断だけの依頼では作成しません。相談が実装依頼へ変わった時点で
作成してください。

この運用は、親checkoutを実装用に切り替える代わりに、タスクごとのcleanなworktreeを
用意するものです。作成時には `origin` の最新default branchをfetchし、そこから新しい
非保護branchを作ります。親checkoutのbranch、HEAD、index、working treeは作成前後で
変わらず、親checkoutがdirtyでも変更・破棄しません。

## 初回repositoryの準備

commitに必要なGit identityが不足する場合、Codexは親checkoutで次を実行できます。

```sh
codex-worktree prepare --user-name Daiki48 --user-email daiki@dnfolio.me
```

originのfetch/push先が同一GitHub repositoryであることを確認し、local/globalの有効な`user.name`と`user.email`を保持して、不足するkeyだけlocal configへ補完します。既存値が空・重複・不正なら上書きせず停止します。指定値はこのdotfiles所有者の既定であり、別のidentityが必要なら明示してください。設定は同じrepositoryのworktreeにも共有されます。

`create`は最新のremote default branchをfetchするため、手動fetchを前提にしません。初期化済みremoteなら、localにcommitがなくても作業用worktreeを作成し、親のstaged/untracked fileを保持します。空remoteの初回公開、originの推定、無関係な履歴の統合は行いません。空remoteでも`prepare`によるidentityの補完は可能です。

## 初回インストール

CLIとRust製hook/helperのrelease build・配布、`codex-autonomous` permission profileとmanaged workspace rootの設定・移行は次のコマンドで行います。何度実行
しても既存のローカル設定や認証情報を壊さない冪等な移行です。

```sh
cargo run -- codex
```

installerは`HOME`がpassword database上のcurrent account homeと一致し、`~/.local/bin`が
`PATH`に含まれることを事前検査します。不一致時は書き込み前に停止します。設定を反映するため、
実行後はCodexを再起動してください。同じmulti-call binaryをowner-onlyのregular fileとして
hookとhelperのcanonical pathへatomic installし、内容hashで更新を管理します。
profileはbuilt-in workspace権限を継承し、各workspace rootの`.git`だけを明示的にwriteへ
上書きします。旧`sandbox_workspace_write.writable_roots`も新profileへ保持移行し、`~`は検証済みの
account home、相対pathは移行実行directoryを基準に絶対pathへ正規化します。既存profileの通常table・
inline・quoted・dotted表現を正規化して保持し、legacy rootとの競合では新profileの明示値を優先します。
root path自体も`~`・相対・末尾slash・実在symlinkを同じ基準で正規化します。同値pathに矛盾する
profile値、不正なcontainerや値の型は黙って選ばず停止します。
このpath権限はprocessを限定しません。managed PreToolUse hookは通常のGit、GitHub、helperと明示的な
破壊操作を検査する運用guardであり、任意programを敵対的に封じ込めるsandboxとは扱いません。
helperをcanonical pathから起動できることを確認できます。
private helperの導入・更新中に中断した場合は、owner-onlyのpending journalと内容hashが示す
到達可能な途中状態だけを次回setupで再開し、不整合なfileやstateは変更せず停止します。

```sh
codex-worktree --help
codex-delivery --help
```

## 標準手順

### 未反映の変更がないtaskの明示的な終了

PRを作成しなかったtask、または`gh pr merge`でmerge済みのtaskのうち、納品物と必要なIssue記録を保存し、未反映の変更がないものは、固定headを指定して自律的に終了できます。未commit変更の破棄は許可しません。

```sh
codex-worktree retire --task-id <task-id> --head <40桁SHA>
```

親checkoutがcleanで最新のdefault branchと一致し、作業headがその履歴に到達していることが必要です。
tracked/untracked/ignoredの変更、固定headに含まれないcommitを持つremote作業branch、delivery receipt/state、未回収の登録済み成果物、別taskのlock、使用中のpathは拒否します。
remote作業branchの先端が固定headに含まれる場合は終了でき、remote作業branchは削除せずに残します。delivery記録を持つtaskは引き続き`codex-delivery finish`を使います。検証後はnative Gitのunlock/removeとローカルbranchの通常削除だけを行い、forceやpruneを使いません。
manifestに固定headと`retiring`/`retired`を保存するため、途中停止は同じ指定で再開できます。`doctor`は終了済みをcompletedとして扱います。
固有データは先に規約どおり退避し、この操作に未コミット変更の破棄を任せないでください。

以降のhelperコマンドは、対象repositoryの親（main checkout）から実行します。既定branch
以外のcheckoutや、すでに作成したlinked worktreeから、別worktreeを作成・診断しないで
ください。

### 作成

Issueをtask IDにする場合:

```sh
codex-worktree create --issue 22
```

明示したtask IDとbranchを使う場合:

```sh
codex-worktree create --task-id task-api-refresh --branch feat/api-refresh
```

`--issue N` と `--task-id task-...` は同時に指定できません。両方を省略すると安全な
timestampベースの `task-...` IDが生成されます。branchを省略すると `feat/<task-id>` が
生成されます。Issue番号は1以上、task IDは `issue-<番号>` または `task-` で始まる安全な
IDにしてください。branchは `feat/`、`fix/`、`docs/` などの許可された作業用prefixを
使い、保護branchや既存branchを指定しないでください。

コマンドは作成したworktreeの絶対pathを標準出力へ返します。返されたpathを次の操作の作業directoryとして
明示して実装、testを行います。sessionの開始directoryと異なる場合は、`git -C <返された絶対path> ...`のように
対象worktreeをcommand内で明示すると取り違えを防げます。

privateなGitHub HTTPS originでは、`codex-worktree`が既存のGit credential設定とtoken環境変数を隔離し、
owner-onlyの一時GH設定と固定したsystem `gh auth git-credential`だけで認証します。tokenをURL、引数、manifest、
logへ展開しません。SSH origin、GitHub以外のHTTPS origin、不正形式やcredentialを含むURLにはこのhelperを
追加せず、従来どおりfail-closedにします。

PR作成時は`--head`で作業branchを明示し、push済みのHEADであることを確認してから`gh pr create`を実行します。

```sh
codex-worktree create --issue 22
# 出力例: /home/user/.codex/worktrees/5-owner--4-repo/issue-22
```

作成されるpathは次の形式です。

```text
$CODEX_HOME/worktrees/<length-owner--length-repo>/<task-id>
```

`CODEX_HOME` 未設定時は
`~/.codex/worktrees/<length-owner--length-repo>/<task-id>`です。repository名は
`owner/repo`を小文字化し、各segmentの文字数を付けることで、区切り文字を含む名前同士も
曖昧にならない管理keyにします。taskごとのmanifestはrepository管理rootの
`.state/<task-id>.json`、lifecycle lockは`.locks/lifecycle.lock`に保存され、Git
worktree自体もlocked状態で保持されます。これらのmetadataやlockを作業用ファイルとして
編集・移動しないでください。

### 一覧・診断

親checkoutへ戻り、管理対象を一覧表示します。

```sh
codex-worktree list
codex-worktree doctor
codex-worktree doctor --task-id issue-22
```

出力は `task ID<TAB>状態<TAB>詳細` の形式です。代表的な状態は次のとおりです。

- `ready`: cleanで再開可能
- `dirty`: commit前または未追跡の変更あり。変更を保持したまま再開可能
- `interrupted`: worktree作成完了前に処理が中断。`recover`による再検証が必要
- `diverged`: 中断後にworktreeのHEADが作成時baseから変化。自動復旧不可
- `missing`: worktree directoryがない
- `unregistered`: Gitのworktree登録がない
- `branch-mismatch`: manifestのbranchと現在のbranchが異なる
- `invalid` / `failed`: manifestまたは作成処理に問題がある

`doctor` は全対象が `ready` または `completed` の場合に成功し、それ以外の状態があれば異常終了します。
診断は変更を自動修復せず、dirtyな変更、未commit、未pushをclean/reset/削除しません。

### 再開

異常終了、端末再起動、作業場所を見失った場合は、まず一覧と診断を確認してから再開pathを
取得します。

```sh
codex-worktree list
codex-worktree doctor
codex-worktree resume --task-id issue-22
cd "$(codex-worktree resume --task-id issue-22)"
```

GitHub側でPR branchを更新した場合は、local HEADとGitHubの最新PR headを照合し、親checkoutから次の正規形で同期します。

```sh
codex-worktree sync --task-id issue-22 --expected-head <同期前の完全SHA> --expected-remote-head <GitHubで確認した完全SHA>
```

helperはmanifestに登録されたrepository・task branch・pathだけを扱います。親checkoutはcleanなdefault branch、taskはcleanなready worktreeで、Git操作中でないことが必要です。task branchだけをprune・tag取得なしでfetchし、指定remote SHAと祖先関係を照合します。fetch後はremote SHAを再取得し、merge直前にlocal HEAD・manifest・origin・clean状態・Git操作中でないことを再検査して、fast-forwardだけを行います。親checkoutとmanifestのbaseは変えません。未commit・未追跡変更、ignoredファイルの上書き、分岐、SHA不一致、想定外の状態では保持して停止し、reset・stash・forceで解消しません。

lifecycle lockはmanaged helper同士を直列化します。通常Gitやremoteの更新とは原子的な排他にならないため、同期対象を触る他のGit操作は同時に実行しないでください。同期後の不一致を検知した場合も自動rollbackせず、現在の状態を保持して報告します。

既存PRの `gh pr update-branch` が競合で止まった場合は、担当sessionまたは実装workerが、
親checkoutから次の正規形で取り込みを開始します。HEADにはlocalとPRで一致する完全SHA、
baseにはoriginの現在のdefault branchの完全SHAを指定します。

```sh
codex-worktree merge-base --task-id issue-22 --pr 7 --expected-head <作業branchの完全SHA> --expected-base <default branchの完全SHA>
```

通常sessionは `resume` などで記録した現在の担当とwriter leaseを確認します。
coordinator管理下では、現在の実装workerの世代・生存lease・担当worktreeを照合します。
別sessionの有効な担当記録が残っている場合は停止します。引き継ぐ際は旧担当の作業を止め、
明示した引き継ぎ境界を既存の `codex-worktree completion` で記録してから進めます。
helperは、同一repositoryのopen PRにGitHubが競合を報告していることと、originの実refを取得の前後で照合します。
親checkoutと作業worktreeはcleanで、進行中のGit操作がないことが必要です。
worktree固有configやbranchのmergeOptionsが設定されている場合は取り込みを拒否します。

- 終了コード `0` では、取り込み結果が作業worktreeのindexに残ります。
- 終了コード `3` では、同じworktreeに `MERGE_HEAD` と通常のGit競合が残ります。

いずれも担当が同じworktreeで `git status` と `MERGE_HEAD` の完全SHAを確認します。
競合があれば解消したpathを明示してstageし、取り込み結果を検証して通常の `git commit` で確定します。
既存作業branchへの通常push後は、新しいHEADでレビューとCIを行います。
中断後は同じtaskを再開して既存のマージを確認します。取り込み開始コマンドを再実行すると進行中の操作として拒否されます。

`resume` が返すのはpathだけで、directoryの移動や変更のclean化は行いません。`ready` と
`dirty` のworktreeだけが再開対象です。`missing`、`unregistered`、`branch-mismatch`、
`invalid`、`failed` の場合は、該当taskのmanifest、Git登録、branch、作業内容を保全した
まま停止し、手動で削除・作り直しをしないでください。locked worktreeの復旧やcleanupは
metadataとの不整合や変更消失を招くため、対象pathとtask IDを確認してから別途判断します。

作成済みworktreeの登録・branch・path・common Git dir・作成時HEADがすべて一致する一方、
manifestが`creating`のまま残った場合だけ、`doctor`は`interrupted`を返します。次の
単独commandで同じ安全条件をlock内でもう一度検証し、manifestを`ready`へ進められます。

```sh
codex-worktree recover --task-id issue-22
codex-worktree resume --task-id issue-22
```

`recover`はworktreeを作り直さず、reset、clean、削除を行いません。それ以外の異常状態は
変更せずに拒否します。

## 状態とライフサイクル

### 検証成果物の作成と回収

build・VM・containerの使い捨て成果物は、親checkoutから次のcommandで作成する領域へ集約します。

```sh
codex-worktree artifacts --task-id task-example
# 返されたpathをCARGO_TARGET_DIR、VM出力先、Podmanのroot/runrootなどへ指定する
codex-worktree clean-artifacts --task-id task-example
```

領域は`<repo-key>/.artifacts/<task-id>`、所有記録は`.state/<task-id>.artifacts.json`です。
同一taskの再取得は冪等です。未登録directoryの採用、symlink、所有者・inodeの不一致を拒否します。
markerは編集しないでください。source、納品物、唯一の証拠、本番データは置けません。

検証process・VMを停止し、containerをnative commandで終了・unmountしてから回収します。
成果物領域は0700で、同一UIDの検証process専用です。helperはsudoなしのlsofで同一UIDの
open pathとmountを確認し、使用中・確認不能なら保持します。rootや他UIDの常駐serviceに
この領域を渡さないでください。containerの別namespaceのmountはnative lifecycleで解消します。
Podmanはtask専用root/runrootと`--rm`を使い、通常のhostのcontainer領域を混在させないでください。
`finish`はworktreeの終了条件を証明した後、登録済み成果物も削除します。PRなし作業は
報告前に`clean-artifacts`を呼び、未commit変更を含むworktree本体を保持します。
登録済みの使い捨て成果物はtrashへ移し替えず破棄します。異常や削除失敗では保持して再開します。
owner marker・task・path・device/inodeが一致する登録領域では、検証で作成したGit fixtureも領域全体とともに回収します。
source/worktree/common Gitや別taskへは触れず、symlinkの先もたどりません。通常のcache内のGit repositoryは引き続き保護します。

再起動等でdevice番号だけが変わり通常cleanupが拒否される場合、ホスト上で全writer・VM・containerの停止とmount不在を確認後、
`codex-worktree archive-artifacts --task-id <ID>`で旧領域と元markerを削除せず退避できます。
Linux専用で、検証済みready manifestとmarkerのtask/path/common Git、所有者・private mode・同じinodeを要求します。
worktree本体が欠損していてもmanifestが有効なら退避できますが、sourceの復旧やtaskの完了・pause解除は行いません。
退避先は`<repo-key>/.artifact-archives/<task-id>/`です。`data/`に全内容、`owner.json`にmarkerの複写、
`registered-owner.json`に元markerを保持します。device以外の不一致、使用中、mount、既存退避との衝突は拒否します。
コンテナの特殊fileも同一filesystem内のrenameで保持し、copy+deleteへfallbackしません。別UIDのprocessはホスト側で確認してください。
markerを先に移すため途中失敗時の通常create/cleanupは拒否され、同じarchive commandで再開できます。
退避は自動cleanup対象外で、別ディスクへのroot移行時も全内容を保持してください。削除や復元は個別に所有・使用・内容を確認する別操作です。
退避完了後は通常の`artifacts`で新しい領域を作成できます。同taskに既存退避がある間の追加退避は拒否します。
通常の`validate`や`clean-artifacts`の安全条件は変わりません。

セッション終了hookや常駐daemonによる削除ではなく、上記commandをAGENTS/execute-planの
完了手順に組み込む運用です。進行中のsourceを年齢だけで消す処理はありません。
一覧とdoctorは、delivery記録が一致しworktree・登録済み成果物がなくなったtaskを
`completed`（正常終了）と表示します。単にpathがないだけのtaskは引き続き`missing`です。
完了記録は旧version 1と現行delivery形式を認識し、未対応のversionは受け付けません。
形式が対応していても、識別情報・所有・権限・成果物回収の検査は省略しません。

作成処理はおおむね `creating` → `ready` の順でmanifestを更新します。作成中に失敗した
場合は`failed`と詳細を記録します。強制終了で`creating`が残った場合は、上記の`recover`
だけが検証済み状態へ進めます。helperは同じrepository管理rootのlifecycle lockを取得して、
同じtask ID、path、branchの競合を防ぎます。

PRが未mergeの間はworktreeを自動削除しません。mergeは必要なcheckの成功、conflictなし、最新baseを確認してから
`gh pr merge`で行い、merge後は`codex-worktree retire`でworktreeとbranchを片付けます。
merge済みのremote作業branchが残っていてもretireできます。retireはremote作業branchを削除しないため、残したくない場合は
GitHubのrepository設定でAutomatically delete head branchesを有効にします。`codex-delivery`の
receipt・gateを使う経路も任意で残しています。
未commit・未push・dirtyな変更を破壊する操作も実装しません。失敗、timeout、pending、dirty、
stale、conflict、判定不能の場合はPR・branch・worktreeを保持し、`list`と`doctor`で再開点を
確認します。

`codex-delivery`を使う場合は、`finish`が管理root内の対象についてrepository、task、branch、PR、merged状態、
head commitのmain到達性、clean、未pushなしを厳格に証明できた場合だけmanaged cleanupを許可します。
これは任意削除の許可ではありません。管理root外や証明できない対象は直接削除せず、
`codex-trash put --reason <理由> <path>...`で退避してください（物理削除はDaikiが`codex-trash empty`で行います）。deliveryの固定SHA、
review、CI、Ruleset、risk確認は[Codex delivery運用ガイド](codex-delivery.ja.md)を正本とします。

## rollback

運用を旧single-checkout方式へ戻す場合は、Daikiが明示的に
`CODEX_WORKTREE_MODE=single-checkout`を設定してから`execute-plan`を使い、親checkoutを
使う方式へ戻します。rollbackでも既存worktree、branch、manifest、lockは保持します。
既存taskの変更やPRを失わせるためにreset、clean、branch削除、worktree削除を行わないで
ください。

## deliveryとの境界

`codex-delivery`を使う場合（固定SHAのreceiptを残したい場合や、`codex-task`の並行task）は次の経路を使います。
通常の作業では必須ではありません。
各commandでは`--task-id`、`--pr`、`--head`、`--plan-id`、`--plan-version`を明示します。review記録では
`--risk`、`--tests-passed`を必須とし、high/criticalは`--independent-review-passed`、criticalで
別の高リスク境界をreviewした場合だけ`--specialist-review-passed`も指定します。

```text
(autonomous: record-review | human-required: approve-review)  ->  deliver  ->  finish
```

`record-review`は、repository、PR、固定head SHA、Plan ID、risk分類、testとriskに応じたreviewの完了証拠を
receiptとして記録します。riskとは別にdecision requirementを判定し、仕様・既存権限・rollback・検証を
確定できる場合は全riskで`record-review`を使います。Daikiだけが決められる事項がある場合は明示回答後に
`approve-review`を使い、技術gateが不明または失敗ならblockedとしてreceiptを作りません。receiptと
現在のSHAが一致し、delivery直前に再取得したGitHub Actions checkが`success`・`skipped`・`neutral`
（workflow不在の`local-validation`では固定SHAのlocal検証完了）、actionable=0、未解決thread=0、選択したremote gateが成立した
場合だけ`deliver`へ進みます。

既定はlive Rulesetを要求するstrict modeです。GitHub Free/private repositoryでは、`record-review`
または`approve-review`、`deliver`、`finish`へ`--gate-mode github-free-private`を明示します。
このmodeは保証差によりriskをhigh/criticalとし、Rulesetの代わりにlive private repository identityと
decision receiptを検証します。403やnetwork
errorから自動fallbackせず、modeを省略した既存commandとv1 receiptはstrictとして扱います。

hosted/self-hosted CIを使わない方針をDaikiが明示承認した場合だけ、high/criticalの
`approve-review`、`deliver`、`finish`へ`--gate-mode github-free-private-local`を明示できます。
このmodeはPRのlive baseと固定headのworkflowが双方とも不在、またはすべて厳密なタグpush専用であること、private repositoryとPR/reviewのlive検証を要求し、
固定headのlocal testをreceiptへ記録します。タグpush専用の条件は[delivery運用ガイド](codex-delivery.ja.md#github-freeprivate-local-only)を参照してください。
PRやbranch pushのCIがあれば通常CIを使い、`record-review`やCI failureからの自動fallbackには使えません。存在するActions checkの成功も必須です。

PRのbaseと固定headの双方にworkflow YAMLが存在しない通常のrepositoryでは`--gate-mode local-validation`を使い、product固有の
format、lint、型検査、test、buildから該当するlocal検証を固定headへ記録します。CI不在だけを理由に
human approvalやrisk引き上げを要求せず、workflowが存在するbase/headやCI failureからは選択しません。固定headにGitHub Actions checkが存在する場合は全件の完了と成功系conclusionも必須です。

確認待ち、blocked、delivery途中の異常で、PR、branch、worktreeを自動cleanupしません。

## 安全境界

- `codex-worktree`で作ったworktreeは、作成・診断・再開・recover・登録済み成果物の管理・retireを
  `codex-worktree`で行い、`git worktree remove/prune`を直接実行してmanifestと実体を食い違わせないでください。
  各ツール標準のworktree機能や`git worktree`で作ったworktreeは、その手段で管理します。
- managed cleanupは既知の再生成可能なignored directoryをworktreeとともに破棄できます。
  `.codex-trash`、未知のignored artifact、tracked/untrackedの変更があるworktreeは保持して停止します。
- worktree本体やソースは容量・件数・経過日数を理由に削除しません。本体のcleanupは、
  merge済み・clean・未pushなしを確認した対象（`codex-worktree retire`または`codex-delivery finish`）に限定します。
  再生成可能なキャッシュは、`clean-disk`が使用中・追跡状態・保持期間を確認して別途回収します。
- 親checkoutのbranch切り替え、index、working treeを変更しないことを作成前後に検証します。
- `origin` のfetch/push先とrepository identityを検証し、最新default branchのOIDを確認して
  からbranchを作成します。
- manifest、lock、認証情報、session情報、local databaseを公開repositoryへcommitしないで
  ください。
- `CODEX_HOME`自身と既存の親componentにsymlinkを使わず、helperが検証した管理rootだけを
  使用してください。
- pathやtask IDを手入力で組み替えず、helperの出力と `resume` の結果を使ってください。

## 対象外

build outputなどの使い捨てファイルはtask別の登録済み成果物領域へ分離します。
portやtest databaseなど、ファイル配置だけでは分離できないruntime resourceの管理は対象外です。
release、protected branchへのpush、任意のworktreeやbranchの削除は、この運用の自動処理には
含めません。mergeは必要なcheckの成功を確認してから`gh pr merge`で行います。

関連するOpenAI公式のmanaged worktree rootの説明は、[Git worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees)
を参照してください。
