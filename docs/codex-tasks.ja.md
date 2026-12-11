# Codexの並列タスク運用

`codex-task`は各host内でtaskを永続化し、別々のmanaged worktreeとworkerで開発します。
Fedora上のproductはFedora、WSL2内のproductはWSL2で実行します。SSHでFedoraへ接続した場合も、
接続先のhome・repository・認証・状態を使います。接続元の設定値は持ち込みません。

## 通常セッションの終了時の記録

通常の実装でも`codex-worktree create/resume/recover`はsession（Codexは`CODEX_THREAD_ID`、Claude Codeは`CLAUDE_CODE_SESSION_ID`）に担当taskを結び付け、`$CODEX_HOME/worktrees/.sessions`へ0700/0600で保存する。永続coordinator taskの再登録は行わない。

Stop hook（Codexは`--completion-stop`、Claude Codeは`--claude-stop`）はセッションの終了を阻止せず、継続promptも返さない。そのsessionの担当を照合し、coordinatorが監視を引き継いだtaskだけを引継ぎ済みとして記録する。それ以外の未完了taskは記録に残り、同じTask IDの`resume`で再開できる。照合に失敗しても終了は妨げない。最後まで進めるかはhookではなくAGENTSとSkillの完了条件に従い、完了はdeliveryのcompleted記録とworktree・成果物の回収、または正規retireで確認する。

調査のみでworktreeを開始しないsession、別sessionの担当は対象外。coordinatorが起動したworkerにはtask/世代markerを渡し、保存されたrunと生存lockを照合して段階報告を妨げない。markerは権限を与えず、sandbox・approval・Git hookを変更しない。

明示された途中納品や停止は`codex-worktree completion --task-id <ID> --boundary user-stop|changes|pr|merge|human-decision --reason '<具体的根拠>'`へ記録する。技術的な失敗、CI待ち、便宜的な分割は例外理由にならない。例外はtask完了を意味せず、worktreeや未統合差分を保持する。`resume`は同じsessionの停止記録を再度有効にする。利用者のInterruptをhookから取り消したり、停止したPCを起動したりはしない。

既存sessionへhookを後付けできたとは扱わない。正規setupでStop定義を移行し、Codexのhook一覧で有効・信頼済みであることを確認した新規sessionから利用する。新規・変更hookのtrust確認が要求される場合は`/hooks`で対象定義を確認する。Stop hookは終了を阻止しないため、hookの有効・信頼を無人完走の証拠にしない。古い未登録worktreeは所有とwriterを照合して`resume`し、自動で一括取得しない。

## 導入と会話からの利用

dotfilesで`cargo run -- codex`を実行すると、既存helperと同じ検証・更新契約で`codex-task`を導入します。
Codex CLI、Git、GitHub CLI、Rust toolchainは既存の導入を使います。Codex・Claude Code・
Antigravityの新規セッションで、`parallel-development` Skill（`~/.agents/skills/parallel-development/SKILL.md`）が
複数Issueの依頼・別taskの追加・再開をCLIへ変換します。
通常の単発実装は従来の`execute-plan`を使います。

```sh
codex-task doctor --json
codex-task submit --task-id issue-123 --objective 'Issue #123の受入条件まで実装する'
codex-task submit --task-id issue-124 --objective 'Issue #124の受入条件まで実装する'
codex-task start
codex-task list
codex-task show --task-id issue-123 --json
codex-task events --task-id issue-123 --json
codex-task ack --task-id issue-123 --through 42
```

### workerの実行役

taskごとに、workerとして作業するエージェントCLIを`--executor codex|claude|antigravity`で選べます。
既定は`codex`です。Codex・Claude Code・Antigravityのどのsessionから登録してもよく、登録した側と
実行役が違ってもかまいません。後続taskは親と同じ実行役を引き継ぎます。

```sh
codex-task submit --task-id issue-125 --objective 'Issue #125の受入条件まで実装する' --executor claude
codex-task resume --task-id issue-125 --instruction 'Antigravityで続ける' --executor antigravity
```

- `codex`: 従来どおり`codex exec`を、`codex-autonomous`・auto-review・共通hookの設定で起動します。
- `claude`: `claude -p --permission-mode auto`を構造化出力（`--json-schema`）で起動します。
  `~/.claude/settings.json`に共通hookが登録されていることを起動前に確認します。
- `antigravity`: `agy`を構造化出力（`--json-schema`）で起動します。`~/.gemini/config/hooks.json`に
  共通hookが登録されていることを起動前に確認します。

どの実行役も同じ報告schema・task worktree・停止要求・子process回収を使います。レビューと診断の段階は
読み取り専用で起動します（Codexはsandboxを`read-only`、Claude Codeは編集toolを無効化、Antigravityは
`--sandbox`）。Codex以外の読み取り専用はOS sandboxより弱いため、Git/GitHubの書込みは共通hookで止め、
reviewでは起動前後のHEADと作業treeを比較して、変化があればreviewを失敗として診断へ戻します。
診断は親checkoutで動くため比較せず、promptの指示に依存します。

- 実行役は登録時に保存し、既存taskの再登録で`--executor`を省略すると保存済みの実行役を保ちます。
  違う実行役を指定した再登録は、taskを変更せずに拒否します。
- 実行役の変更は`resume --executor`だけで行い、workerの停止を同じlock下で確認してから、追加指示と一緒に保存します。
- 起動前に、各CLIの設定でshell tool（Claude Codeは`^Bash$`、Antigravityは`run_command`）を対象にした
  共通hookが登録されていることを確認します。未登録・別path・全hook無効化（`disableAllHooks`）なら起動しません。
- coordinator（`start`・`run`・`reconcile`）は、どの実行役のtaskでもCodex CLIと既存のCodex設定を前提に動きます。
- 実行役を保存したtaskは、この機能より前のhelperでは読めません。helperを戻す場合は、Codex以外のtaskを先に完了させてください。
- `execution.json`のsession IDは診断用の参照で、Claude Codeでは保存しないsessionのため再開には使えません。

親が作業を分割するときは、`--authorization '利用者の元の目的・明示境界'`を別に保存します。
`--objective`は今回の部分作業です。通常はfinishまで進み、利用者が明示した場合だけ
`--stop-after pr`または`--stop-after merge`を指定します。内部workerの「PRまで」は段階間の
引継ぎであり、上位の依頼の終了境界にはなりません。終了境界へ到達したtaskは
`boundary_reached`となり、未統合のsource・PRを保持します。

親sessionが停止した後、正規の`codex-delivery finish`とworktree/artifact回収を完了済みの場合は、
`codex-task sync-completed --task-id <ID>`で停止taskのphaseを同期できます。
`phase=paused`、`stop_after=finish`、worker停止を確認し、同じrepository・task・branchのcompleted deliveryと
worktree/artifact消失を検証します。証拠がない場合や他の停止境界では状態を変更せず拒否します。
再実行も証拠を再確認してno-opになります。保存済みhead・PR・merge commit・checkpoint・generation・review・receiptは変更せず、
worker、GitHub、delivery、worktree、artifactには操作しません。

代替 PR で解決した場合や更新を見送った場合は、未統合で閉じた PR の判断を記録できます。

```sh
codex-task close-unmerged --task-id task-example --pr 123 --head <40桁SHA> --reason '更新の見送りを判断した根拠'
```

停止済み task の PR 番号、GitHub 上の未統合・クローズ状態、PR と clean な managed worktree の
branch・固定 head を照合します。記録後の Stop hook は、同じ状態をローカルの記録と作業場で照合し、
この task を未完了として扱いません。GitHub の状態は記録時に確認します。
task は paused のままで、worktree、branch、成果物、delivery 記録を保持します。依存 task の
完了条件は満たしません。明示的に `resume` するとこの記録は失効します。

そのPRがrepository単位の納品予約を持っていた場合は、GitHubでclosedかつ未mergeと照合できた後に、
PR番号・task・headが予約の記録と一致する予約だけを解放します（結果の`lane_released`と`lane`）。
`lane`が`mismatch`なら同じPRの予約が別headで残っています。対処は[deliveryガイド](codex-delivery.ja.md)の
「CI起動と納品予約」を参照してください。
openやmerge済みのPRでは照合の段階で拒否し、予約は変更しません。記録済みのtaskで再実行しても、
残っている予約を解放できます。解放後は同じrepositoryの後続PRで`codex-delivery authorize-ci`を
再実行してください。状態fileを手で編集する必要はありません。

既存方針でFree/private経路が明示されているrepositoryは、受付時に
`--gate-mode github-free-private`を付けます。risk下限はhighです。Rules APIの403から推測せず、
live private repository policy、同repositoryのPR、固定headと実mergeのActions・statusを確認します。
既存の停止taskへこの明示policyを反映する場合は、worker停止を確認後、
`resume --task-id <ID> --instruction '<既存許可と次の作業>' --gate-mode github-free-private`
を使います。旧review/CIを無効化して実装・検証から再照合し、merge後のpolicy変更は拒否します。

`submit`は登録、`start`は端末から切り離したcoordinatorの起動です。既に稼働中なら重複起動しません。
通常実装の既存PRを引き継ぐときは、まず`list/show`で同じtaskの登録を確認します。未登録なら、
旧writer停止・worktree非使用を確認し、managed worktreeと同じtask IDと実際の`--branch`で登録します。
既存PR・固定head・Plan/版・CI許可と残るdeliveryを目的に保存し、`start`後の`show`で対象PR/headと
CI監視または次段階への接続を確認します。`already_running`だけでは引継ぎ成功とはいえません。
CI待ちを理由にpauseしたり、CI起動だけでfinishまでの依頼を完了報告したりしません。
親終了後の継続が許可された場合だけ引継ぎを報告し、親継続の指示があれば監視を続けます。
Codexのshell sandboxからは、既存approvalで同UIDの通常ホスト側に`start`／`run`／`reconcile`を渡します。
子Codex runtimeはローカル設定・cache・stateへの書込みが必要で、`setsid`は親sandboxのread-only mountを解放しません。
`doctor`の`host_launch_required=true`はこの状態を示します。子Codexのtool権限・hook・auto-reviewは設定どおり維持します。
登録・状態確認・停止要求・追加指示は通常のsandbox内から行えます。
OSサービスを登録せずに使えます。`run`は前景で継続し、`reconcile`は一度だけ照合・起動します。
`run --poll-seconds 15 --timeout-seconds 3600`のように監視期限を指定できます。
期限到達はCI失敗として扱わず、動作中workerと状態を保持します。

実装workerは検証・commit・push・Draft PRまで、必要な独立レビューworkerは読み取り専用、
統合workerは既存の`codex-delivery record-review→deliver`、後処理workerは`finish`を担当します。
受付を担当するmainが`submit --risk low|medium|high|critical`でレビュー深度の下限を決めます。
既定はhighです。実装workerの報告では引き下げず、必要な場合は引き上げます。
受付時点でlow/mediumと判断できた場合は実装時のself-review、高以上は別workerの独立レビューを使います。
通常CIの起動はGitHub Actionsへ渡し、利用可能なrunnerへの割り当てはGitHub Actionsが管理します。
同時実行数とPC資源はrunner運用側で管理します。
Codexがworkflowと用途を確認して既存CI起動labelを選び、`submit`または停止回収後の`resume`へ`--ci-label <既存label>`を渡します。
固定HEADのレビュー後、RustがPR・HEAD・最新baseとlabelの実在を照合し、repositoryの納品予約を確保してlabelを追加します。
納品はrepository単位で排他し、CI check、review、finishに必要な証拠を確認します。

CI起動用のAI workerは起動せず、RustがCI成功または後述のlocal gate条件を確認してから統合workerを起動します。
GitHubの[label API](https://docs.github.com/en/rest/issues/labels#add-labels-to-an-issue)はPR単位です。
照合と追加の間にpushが入る可能性があり、後から検知してもCI起動を取り消せません。
このadapterは固定SHA単位のCI実行認可が必要な運用には使いません。
labelをレビュー証拠には使わず、HEAD/base変更時はレビューを無効化し、merge前に再照合します。
既存deliveryのreview receipt・固定SHA・remote gate・cleanup検証を省略しません。

コードレビュー成功後、coordinatorはCI認可より先に正規の`record-review`と同じ処理でreceiptを保存します。
新規receiptはtaskのPlanと版1を使い、既存receiptのPlan・版・人間の承認は保持します。
保存や固定対象・レビューの照合に失敗した場合はCI起動labelを付けず診断へ戻します。
通常gateはlive baseと固定headのworkflowをAPIで確認してから記録し、workflow不在を推測しません。
CI起動labelがない通常経路も、初回base観測後にこの保存処理を通してから統合へ進みます。
`optional-ci-local`はlabelを付けず、CI観測を通過してから統合担当がreceiptを作成します。

## 保存場所とhost境界

account homeはsetupと同じ検証を使います。`CODEX_HOME`が絶対pathで指定されていれば優先し、
未指定なら検証済みhomeの`.codex`です。既存helperと同じmanaged rootの
`<CODEX_HOME>/worktrees/<repo-key>/.tasks/`にtask、checkpoint、イベント、worker結果を保存します。
worktree自体は既存の`<repo-key>/<task-id>`を再利用します。

task stateは0700 directory・0600通常fileに限定し、symlink・hardlink・他UID・別hostのstateを拒否します。
host参照にはmachine-idとUIDのhashを使い、実hostnameは保存しません。
stateを共有home・ネットワーク共有・別OSへコピーして分散lockとして使う運用は未対応です。
同じrepositoryを別checkoutへ無断で再紐付けすることも拒否します。

XDG変数はこのtask stateの配置を上書きしません。XDG_CONFIG_HOME等は必要な子processへ明示的に渡します。
ユーザーSkillsはHOME配下、global instructionsとrulesはCODEX_HOMEの公式探索場所へsetupが配置します。
非標準CARGO_HOME／RUSTUP_HOMEは、このworker adapterでは未対応として診断します。

生のCodex JSONL、shell引数、APIレスポンス、認証情報はログへ保存しません。
workerのthread参照・正常終了情報・構造化した結果だけをhost内へ保持します。
`show --json`の`ci_evidence`には、head・base・実際のCI対象SHA、観測時刻（Unix秒）、必要checkと
個別check run／commit statusを保存します。check ID・app ID/slug・check suite ID・状態/結論・参照URL、
status ID・提供者ID/login・対象SHA・更新時刻・参照URLを含みます。Actionsはcheck suiteから
公式APIで取得したrun ID/attempt・runの対象SHA・状態/結論・URLを別に保存します。
check suite IDをrun IDとして扱いません。Actions以外の提供元や未提供のURL等は`null`です。
head/base変更時は旧成功を無効化し、API失敗時は`ci_evidence`と成功状態を消して
`ci_observation_error_at`へ失敗観測時刻を残します。統合・後処理の起動直前にも再観測して保存します。
merge後もreceiptに記録したgateを使います。任意のリモートCIを起動せず固定headをローカルで検証する場合は、リポジトリの非公開方針を登録し、`submit` または停止回収後の `resume` で `--gate-mode optional-ci-local` を指定します。CI起動labelは指定しません。保存先と適用条件は[納品ガイド](codex-delivery.ja.md#任意ciの事前方針)を参照してください。
local gateの`ci_state`はCI成功と区別した`local_validation`です。`ci_evidence.workflows`には
live base・固定head・main側対象commitのSHA、tree SHA、workflow一覧を保存します。
旧task JSONでこれらがない場合はstrictを既定とし、現在の一次情報で再観測します。
APIレスポンスのログ本文・check出力・annotations・認証値は保存対象にしません。
目的・引継ぎ・結果には非公開productの情報が含まれ得るため、これらも公開repositoryへcommit・転載しません。
CLIは外部Issue更新を直接組み立てず、既存の対象repositoryの運用と公開範囲を守るworkerが必要な記録を行います。

## 所有権・停止・復旧

状態の短い更新lock、coordinatorの生存lock、taskごとのwriter生存lockを分けています。
worker生存lockは子processへ継承し、coordinatorやworker監督processが異常終了しても、
旧workerが残る間は新writerを起動しません。heartbeatやPID番号だけでは所有権を奪いません。

```sh
codex-task pause --task-id issue-123
codex-task list --json
codex-task resume --task-id issue-123 --instruction '確認した判断と次の作業'
codex-task start
```

`pause`はworkerへ停止を要求し、既存のLinux process-tree監督が子processを回収します。
`resume`はworkerの状態と生存lockが解放されるまで拒否します。古い実行世代の結果を新しい結果へ混ぜません。
完了報告前に中断した場合も、旧writer停止を確認した後に既存のGit・PR・delivery状態から再開します。
技術的なblocked、未分類の判断待ち、中断、反復修正は、旧writerの停止確認後に読み取り専用の
`diagnosis`へ戻します。診断は元のauthorizationと親のfile分割、原因、証拠、次の対応、解消条件を
分け、修復・再分割・元依頼内の後続task登録へ接続します。高riskや回数だけで人間待ちにしません。
真正な製品・scope・新権限・費用・不可逆性・重大リスクの判断だけ、質問・影響・推奨案を保存して
`awaiting_decision`へ返します。利用者によるpauseと終了境界は自動解除しません。

同じ原因・証拠での診断再試行は有限です。3回の再試行後も進展がなければ`waiting`へ移し、
CI/Git状態、後続task、hostの実行可否、非秘密のworkspace相対pathのmetadataをRustが120秒ごとに
監視します。変化がない限りAI workerを再起動せず、変化後に再診断します。
watch_pathsは診断が指定する相対pathで、絶対path・親参照・.git・symlink経由は拒否し、内容を読みません。
外部条件を直接観測できない場合は、その条件を反映する非秘密file等の観測対象を指定します。
OS停止中の実行はできませんが、同hostで次回start/runしたときに保存状態から再照合できます。

コードレビューは固定差分と比例したlocal検証を確認します。CI起動と成功はその後の段階です。
Rustはレビュー後に委任済みの既存labelだけをPR/head/baseと照合して付与し、最大5分の状態反映待ちを
挟んで実CIを観測します。CI未起動やadmission failureだけでコードレビューをblockedにしません。
label操作の一時失敗を診断して外部待機となった場合、Rustが同じ委任済み操作をbackoff付きで再照合します。
CI fingerprintが変わらなくても復帰でき、成功後は旧CI証拠を無効化して実CIの完了を待ちます。
新たな権限を追加したり、真正な判断待ち・利用者のpauseを解除したりはしません。
CI状態が15分進まない場合は診断へ渡し、許可内の再実行・復旧と外部待機を区別します。

main CI失敗では後続mergeのbarrierを維持し、読み取り専用診断から元依頼内の修復task/PRを登録できます。
`purpose=repair-main-ci`で1件に限定して紐付けた修復taskだけ、親barrierを通せます。
同時に分割した通常の後続作業は例外を継承しません。修復PRのmain CIにも失敗した場合は、
同じ明示的な親子関係で次の修復を紐付けます。元の失敗証跡を保持し、修復task完了後に修復mergeの成功・
固定head・元mergeからの祖先関係を再観測した証拠を別に保存してから、元taskのfinishへ進みます。
元のreceipt、PR head CI、review、live policy、main到達性、cleanupのhelper検証は維持します。
CI待ちにはCodexを起動せず、Rustが現在のPR・head・base・test merge commitとcheck/statusを照合します。
実装workerが既存PRと固定headを報告して外部待機した場合もCIの変化を観測します。
変化後は診断へ戻し、必要な実装・独立review・CI認可を経て継続します。観測だけで統合段階へ進めません。
APIエラーはCI失敗と分けてbackoffし、check不足・cancel・timeout・skipのみを成功扱いしません。

### 診断判断の実runtime検証

通常のRust testは固定reportによる状態遷移を検証します。実Codexがreportを選ぶ境界は、
同UIDの通常hostで明示実行するignored testで別に確認できます。先にinstalled helperの
`codex-task doctor --json`がreadyであることを確認し、専用worktreeと
`codex-worktree artifacts --task-id <ID>`の登録済み領域を使います。

```sh
CARGO_TARGET_DIR=<登録済み成果物領域>/target cargo test -p cli real_diagnosis_separates_source_repair_from_live_permission --locked -- --ignored --nocapture
```

非秘密fixtureに対して読み取り専用Diagnosisを2件実行し、実reportを保存・再読込して回収します。
candidate/credential不足と親のfile分割があっても、許可済みのsource修復はImplementationへ戻り、
新しい有料権限の明示承認が必要な作業はAwaitingDecisionへ進むことを確認します。
後者の判断待ちでも独立した前者が起動可能と判定されることと、fixtureの不変も確認します。
診断が後続への再分割を提案した場合は、試験専用stateでの登録と元依頼の継承を確認します。
実装worker・coordinator常駐・GitHub操作・live取得は起動しません。既存taskのstateは使いません。

この試験は現在のモデル・configでの診断と状態遷移の観測です。source実装完了、live受入、
親終了後の無人delivery・cleanupや自然言語判断一般を保証しません。失敗時の報告は成果物領域に
保持されるので、原因を確認し、必要な検証記録を残してから正規helperで回収してください。

### 継続委任による緊急CI検証

CI基盤障害の判断はCodexへ継続委任されています。[deliveryガイド](codex-delivery.ja.md#ci基盤障害時の継続委任)に従い、
人間の対象別再承認は求めません。読み取り専用Diagnosisが観測済みCIと原因を確認し、API不明や既知test失敗がなければ
`outcome=ready`、`assessment.next_action=emergency-ci`でCiEvidence段階へ進めます。
必要ならriskをhighへ上げて独立reviewを先に行います。CiEvidenceはsource・Gitの変更やPRの直接編集を行わず、固定head/baseの
local test/buildとreviewを確認し、private requestと`record-review --gate-mode emergency-ci`で根拠を保存します。
公開記録は正規helperが定型文と検証済み原因区分だけを投稿し、private requestの自由記述は転載しません。
既存receiptの移行は`--replace-receipt`を明示し、既存Planと版を維持します。ready報告後もRustがreceiptと実CIを再検証します。
手動で引き継ぐ場合は旧workerを停止回収し、同じIDを`resume --gate-mode emergency-ci`で再開します。

CIのfailure/pending/missingは実測のまま保持し、承認された範囲に一致する場合だけIntegration/MainCi/Finishへ進みます。
head/baseや根拠の変更では検証・review・receiptを更新し、古い証拠を使いません。
API不明、review未完了、conflict、証拠にないCI状態では進めません。main側は固定base/headを親に持つ同じtreeの実mergeを
検証し、それ以外のmain更新へ免除を広げません。後続taskはstrictから始めます。
workflow/CDの自動起動は停止せず、manual deploy/release/保護解除は含みません。

### workflow不在repositoryのlocal gate

PR payloadの`base.sha`は古い場合があるため、対象branchのlive refを観測の前後で直接照合します。
live baseと固定headのcommit/treeをGitHub APIから取得し、両方の`.github/workflows/`直下に
YAMLが存在しないと確認した場合だけ`local-validation`を選びます。APIエラー、不完全なtree、
対象SHA不一致は不在へ変換せず待機し、どちらかにworkflowがあれば従来のstrict gateを使います。
local gateでも固定headに実在するcheck/statusと必須checkを確認し、test mergeの成功で失敗や未完了を隠しません。
実在checkのcancel・timeout・skipのみ、必須check不足でも統合workerを起動しません。

Review・Integration・Finishのworkerにはgate-modeと観測証跡を明示します。
固定headに比例したlocal検証とriskに必要なレビューを揃え、`record-review`・`deliver`・`finish`の
すべてへ`--gate-mode local-validation`を渡します。local検証はworkerが実行し、通常経路のreview receiptは
coordinatorが統合前に保存します。
strict時は既存parserの契約どおり`--gate-mode`を省略します。`strict`や`strict-ruleset`の明示指定はしません。
head/base一致、最新base、review receipt、未解決thread等の既存delivery gateは引き続きhelperが検証します。
追加pushやbase変更では旧CI・旧レビューを無効化し、現在のheadで実装・検証・レビューをやり直します。

既存PRの通常のbranch更新が競合した場合、担当のImplementation workerは親checkoutから
[`codex-worktree merge-base`](codex-worktrees.ja.md#再開)を使えます。
作業worktreeに `MERGE_HEAD` が残っている場合は、担当・対象SHA・差分を照合した上で同じworktreeで
競合解消、検証、通常commitとpushを続けます。新しいHEADでレビューとCIを行います。

merge後は実merge commitがlive mainの履歴に含まれることを確認し、そのcommitのworkflowと
実在check/statusを観測します。local gateの条件を満たしたときだけmain-ci待機からFinishへ進みます。
Finish起動直前にも再観測し、古い証跡やAPIエラーでは起動しません。mainのworkflow追加をlocalへ読み替えず、
finishの既存receipt・live main・固定headの検証とmanaged cleanupは維持します。

CPU、MemAvailable、disk空き容量を測り、実行枠を決めます。受付task数に固定上限はありません。
host-localの`.tasks/budget.json`で`worker_memory_mib`、`worker_disk_mib`、
`reserve_memory_mib`、`minimum_disk_mib`を調整できます。既定はそれぞれ2048、2048、1024、2048 MiBです。
同じCODEX_HOMEの全repositoryが`worktrees/.task-admission`でCPU枠とRAM・disk予約を原子的に取得し、
workerの子processまで生存lockを継承します。同時起動による同じ空き容量の二重使用を防ぎ、
枠がなければ保存状態を監視しながら次の起動機会を待ちます。予約はOSの使用量上限ではなく、
実測空き容量から稼働workerの予約分も引く保守的な起動判断です。
portやDB等の共有資源は`--resource`で排他し、
依存関係は`--depends-on`で記録します。単なるtext conflictの有無で互換性を保証しません。

CI待ちはAI worker枠を占有しません。実行可能なtaskを段階と待機時間で並べ、review・統合・後処理に
小さな優先度を付けつつ、長く待った実装にも順番を回します。各起動直前にもhost資源を再計測します。
この予約に対応しない旧helperのworker/coordinatorを停止してからhelperを更新してください。
ここでのRAM・diskはCodex実行hostの値です。CI runnerの余力・queue・完了見込を推測して選びません。
`list --json`の`waiting_on`はCI、依存、共有資源、host容量、統合barrier、外部観測、人間判断を区別します。
診断の後続taskはpolicy・risk・CI label・利用者の終了境界を継承します。
workerは既存子taskのID・目的・状態を照合し、同じ作業は`reuse_task_id`で参照します。
再利用では既存childの内容・依存・pause・完了状態を変更しません。別作業を追加する場合は、
`distinct_from`で既存全件との違いを明示します。不明・欠落・所有や許可の不一致は全件登録前に
診断へ戻し、言い換えだけを新taskへ変換しません。従来の同一objective hashの再報告も冪等です。
実装段階で後続taskの先行待ちを指定すると親sourceの完了を待ち、診断中は独立した部分作業へ分けます。
未統合sourceを修復へ戻す`needs_changes`は、通常の後続taskを登録・再利用した場合も親の実装を継続します。
後続の存在だけでは親を待機させず、既存childの依存・pause・完了状態は維持します。外部待機・真正な意思決定・
同じ原因の反復制御と、統合済みsourceの修復専用task/main CI barrierは引き続き優先します。

## OS起動管理と現在の対応範囲

状態遷移の正本は単発照合です。`run`、`start`、将来のOS起動adapterは同じ処理を使います。
`launch-command --json`は起動に必要な実行file・引数・cwd・CODEX_HOMEを返すだけで、OS設定を変更しません。
coordinator自体の異常終了後やOS再起動後の自動起動が必要なら、systemd user service等の任意adapterを使えます。
この初期版はサービス・timer・linger・Windows起動設定を自動導入しません。

WSLのsystemd serviceはWSL instanceを生存させません。停止中は待機し、次回`start`／`run`で照合します。
OS起動adapterを使う場合も、WSL起動前からの処理継続は保証しません。
Linux user/PID namespace・pidfd等の必要機能はdoctorで確認します。利用不能なら安全性を落として実行しません。
worker内のhelperがPIDを照合できるよう、worker専用のmount namespaceで`/proc`をマウントします。
doctorはこのprocfsの作成も確認し、通常の短時間commandの隔離とは分けて診断します。
macOSのhost identity・process監督・launchd adapterは将来対応です。

main CIが存在するrepositoryと、前述の一次情報でworkflow不在を確認できるrepositoryを対象とします。
CI起動に独自labelが必要なrepositoryは、Codexが既存workflowと用途を確認して選択します。新label・deploy承認・追加権限や費用は含みません。
OS起動adapterの導入は今回の対応範囲に含みません。

## 未処理イベントと保持・回収

`events --task-id <ID> --json`は未ackイベントと現在の`event_sequence`・`acknowledged_sequence`を返します。
`--all`で保持中のack済みイベントも確認できます。内容を確認して必要な対応を済ませてから、
`ack --task-id <ID> --through <確認したsequence>`でそのsequenceまでを累積ackします。
表示やackによる削除はなく、確認後に届いた大きいsequenceは未処理のままです。未来のsequenceやackの巻戻しは拒否します。
旧stateにackがなければ、残っているイベントはすべて未処理として読み込みます。旧版が既に捨てた履歴は復元できません。

件数による自動破棄はありません。state全体の安全上限（1 MiB）を超える保存は明示エラーになり、
保存済みstate・worker結果を保持します。長期event archiveは未対応です。

```sh
codex-task retention --task-id issue-123 --seconds 2592000
codex-task collect --task-id issue-123 --json
```

保持期間は既定30日で、`retention`は秒単位の設定だけを保存します。自動削除はせず、`collect`で明示的に回収します。
回収は完了task、worker停止（生存lock取得）、全イベントackを必要とし、進行中・停止中・判断待ちや未ackがあれば拒否します。
期間を超えたack済みイベントと旧worker世代の既知fileだけを回収し、未知file・symlink・危険な権限は保持してエラーにします。
worker fileは更新時刻、イベントは発生時刻を使い、期限と同時刻のものは保持します。
現在世代と最新の結果がある世代は期限によらず残します。task本体・目的・checkpoint・レビュー・最新CI証跡も
期限によらず保持するため、一覧・依存関係・唯一の引継ぎを失いません。task自体の削除は提供しません。
タスク完了後のworktree/artifact回収は従来どおり既存delivery helperで行います。
新しいstate項目を旧binaryは読み込めないため、導入時はcoordinatorを停止して全helperを揃えて更新し、その後再開します。
