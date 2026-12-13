# GitHub CI・Ruleset運用ガイド

このrepositoryでは、ローカルhookを誤操作の早期検出、GitHub ActionsとRulesetを
remote `main` の最終安全境界として扱います。hookは通常のIssue・PR管理を妨げず、
protected branchへの直接push、force push、削除、秘密情報、任意API mutationを拒否します。

## Required CI

`.github/workflows/ci.yml`のjob表示名`required-ci`を唯一のrequired checkとして使用します。
pull requestと`main`へのpushで、次を同じjob内で実行します。

| 検証 | ローカルとCIのcommand |
|---|---|
| hook・helper・Ruleset | `cargo test --workspace --locked` |
| Rust format | `cargo fmt --all -- --check` |
| Rust lint | `cargo clippy --workspace --all-targets --locked -- -D warnings` |

workflowは`contents: read`だけを要求し、credentialをcheckout後に保持しません。
`pull_request_target`は使用せず、forkや未信頼branchのコードへsecretを渡しません。
path filterは設定しないため、required checkがskipされてpendingのまま残る経路を作りません。

## ローカルguardの範囲

Codex・Claude Code・Antigravity CLIのPreToolUse hook（`~/.codex/hooks/block-git-write`）と
Git global hook（`~/.config/git/hooks`）が、設定で強制する規則だけを検査します。

- GitHub操作は`gh`で行い、GitHub APIへのHTTP client直接呼出しを拒否する
- commit message、Issue・PRの本文とcommentにAI署名・生成表記・sessionリンクを含めない
  （`--body-file`で渡した本文fileも検査する）
- 保護branchへの直接push、leaseなしのforce push、remote ref・tagの削除、`--no-verify`や
  `core.hooksPath`の上書き、releaseの変更・repository設定・secretの変更・workflowの手動実行を拒否する
  - 例外として、repositoryが`main`の`.github/agent-dispatchable-workflows`にfile名を1行ずつ
    宣言したworkflowだけは、`gh workflow run <file名> --ref main --repo <owner>/<repo>`の形で起動できる。
    - 起動先が環境変数（`GH_REPO`など）・`gh repo set-default`・cwdに左右されないよう、`--repo`を必須にし、
      宣言も同じrepositoryのremoteの`main`から`gh api`で読む。
    - 入力値（`-f`など）、`main`以外のref、環境変数の前置や`env`・`sudo`などのwrapperは受け付けない。
    - 宣言fileを変えるPRは、agentの`gh pr merge`を拒否し、Daikiがmergeする。agentが自分で許可を広げることはできない。
    - 読み取り中心の検証workflowだけを宣言し、配備・releaseのworkflowは宣言しない。
- `gh pr merge`は、PRのcheckがすべて成功している場合だけ許可する

rebase、merge、cherry-pick、stash、conflict解消、読み取りと書き込みを含むcommandの連結は、
各エージェントの安全機構（Claude Code auto mode、Codex auto-review、Antigravity auto mode）に任せます。
ローカルguardは運用上の検査であり、hookを通らないprogramやdesktop appのGitHub連携は対象外です。

## tagの新規pushとReleaseの作成

確認なしでpushできるStaging tagは、push先のremoteの`main`にある
`.github/agent-pushable-tags`で宣言します。Rustの`regex`形式で1行に1つ書き、
tag名全体と照合します。空行と`#`で始まる行は無視します。宣言を変えるPRはDaikiがmergeします。

```text
^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)-staging\.[1-9][0-9]*$
```

- `git push origin v1.2.3-staging.1`と`git push origin refs/tags/v1.2.3-staging.1`は、
  同名のlocal tagを1件だけ新規作成する場合に限ります。実際のpush URLからGitHubのowner/repoを解決し、
  同じrepositoryの既存tagと宣言を`gh api`で確認します。作業treeの宣言は使用しません。
- 宣言がない、取得できない、正規表現が不正、送り元・送り先が不明、または既存tagへのpushなら拒否します。
  tagの作成とpushは分け、remoteとrefを明示します。既存tagと宣言の読み取りに失敗すると各1回だけ再照合します。
  tagのforce・削除・複数ref、`--tags`、`--mirror`、`--follow-tags`、設定による暗黙のtag送信も拒否します。
  `push.followTags=true`の環境では`--no-follow-tags`で暗黙の送信を無効にできます。
- 有効な宣言に一致しない新規tag（例 `v1.2.3`）と`gh release create`は操作ごとに確認します。
  [Claude Code](https://code.claude.com/docs/en/hooks)は`permissionDecision: "ask"`、
  [Antigravity CLI](https://antigravity.google/docs/hooks/)は保存済み許可を使わない`decision: "force_ask"`です。
  [Codex](https://developers.openai.com/codex/hooks/)のPreToolUseは`ask`未対応のため拒否し、Daikiが実行します。
- `gh release edit`、`delete`、`upload`、`delete-asset`と、`gh api`でのref・release変更は拒否します。

### 自律実行と再開

- 作業branchへの`git commit -m example && git push origin feat/x`は、各操作の検査に通れば実行できます。
  `push.default`が`simple`または`current`で、remote固有のpush refspecがなければ同名branchへのpushでrefを省略できます。
  push URLが1件だけのremoteを使います。remoteも省略する場合は、登録がoriginだけでpush先の上書きがないことを確認します。
  判定できない場合は設定変更とpushを分け、送信先を確認して`git push origin HEAD:refs/heads/feat/x`のように明示します。
- Staging配備を任された場合はrepositoryの手順に従い、検証済みcommitと既存の版、実行中の配備から次の版を決めます。
  pushの成否が不明ならremoteのtagとActionsを照合し、送信済みの操作を重ねず監視を再開します。
  失敗時は原因を解消して再検証し、既存tagの削除・付け替えは行いません。

<a id="github-write-examples"></a>

## Issue・PRの本文を送る例

本文はfileに保存して`--body-file`で渡すと、送信前に全文を確認しやすくなります。
タイトルと本文全体を読み、公開できる情報だけが含まれていることを確認してから送信します。

以下は架空の例です。実行時は `--repo` を現在の origin に合わせ、編集・コメントには対象の番号を1件だけ指定します。

```sh
gh issue create --repo example/project --title '表示例を更新する' --body-file /tmp/example-issue.md
gh issue edit 42 --repo example/project --body-file /tmp/example-issue.md
gh issue comment 42 --repo example/project --body-file /tmp/example-comment.md
```

PR は origin の default branch と、push 済みの作業ブランチを指定して作成します。
本文には関連する Issue を「関連 Issue #42」のように記載できます。

```sh
gh pr create --draft --repo example/project --base main --head feat/example --title '表示例を更新' --body-file /tmp/example-pr.md
```

## Discussions専用helper

`codex-discussions`はcurrent originのGitHub repositoryだけを対象に、固定GraphQL query/mutationを
実行します。helperは正規形の引数とoriginを確認し、認証情報だけをprivate snapshotへ固定してsystem `gh`を実行します。
`HOME`と`XDG_STATE_HOME`もprivate snapshotへ固定し、GitHub CLIが生成する
`gh/device-id`を作業directoryへ書き込みません。終了時に回収し、中断時の期限切れsnapshotも
既知のfile名・所有者・mode・link数を検証してから回収します。
任意query、host/header指定、環境変数の認証・proxy差し替え、wrapper経由の実行は許可しません。

| 操作 | 必須option（すべてに`--repo OWNER/REPO`が必要） |
|---|---|
| categories / list | なし |
| view / comments | `--discussion NUMBER` |
| replies | `--discussion NUMBER --comment-id ID`（親comment） |
| create | `--category-id ID --title TITLE --body-file PATH` |
| edit | `--discussion NUMBER`とtitle/body-file/category-idのうち1つ以上 |
| comment | `--discussion NUMBER --body-file PATH` |
| reply / edit-comment | `--discussion NUMBER --comment-id ID --body-file PATH` |
| close | `--discussion NUMBER --reason RESOLVED\|OUTDATED\|DUPLICATE` |
| reopen | `--discussion NUMBER` |
| mark-answer / unmark-answer | `--discussion NUMBER --comment-id ID` |

`categories/list/comments/replies`は`--limit 1..100`（既定20）と`--after CURSOR`を受け付け、
JSONの`result.pageInfo.hasNextPage/endCursor`で続きを明示します。1回の呼び出しは1ページです。
本文は`/tmp/`配下の絶対pathの通常fileを使います。読み取った同じ内容を検査・保持して送信し、
symlink、別UID、サイズ超過、秘密情報、AI帰属、Copilot mentionを拒否します。

```console
codex-discussions categories --repo Daiki48/dotfiles
codex-discussions list --repo Daiki48/dotfiles --limit 20
codex-discussions view --repo Daiki48/dotfiles --discussion 1
codex-discussions comment --repo Daiki48/dotfiles --discussion 1 --body-file /tmp/discussion-comment.md
```

作成先category、対象Discussion、comment/replyの所属はrepository IDとDiscussion IDで検査します。
編集・close/reopen・回答指定/解除は対応する`viewerCan*`も確認します。書き込み後は独立したqueryで
ID、所属、指定した本文・title・category・状態・回答を照合します。失敗やtimeout時にmutationを
自動再送しません。送信済みの可能性があるため、まず読み取りで現状を確認してください。
GraphQLにはこの操作群の所属・更新時刻を条件にする共通のcompare-and-setがないため、
事前確認から実行までの外部の移動・同時編集を原子的には防げません。read-back不一致は成功扱いにしません。

GitHub側の認証権限は別途必要です。fine-grained PAT/GitHub Appでは対象repositoryの
`Discussions: read/write`と、操作に対応するrepository権限を使用します。helperはcredentialや
scopeを追加しません。削除、repository間の移動、category管理、repository設定変更は対象外です。
公式API契約は[Discussions reference](https://docs.github.com/en/graphql/reference/discussions)、
[Repository reference](https://docs.github.com/en/graphql/reference/repos)、
[Discussions API guide](https://docs.github.com/en/graphql/guides/using-the-graphql-api-for-discussions)を参照します。

変更の適用は既存のmanaged setup/refreshを使います。task worktreeからの
`codex-guardrails`更新は、親checkoutで登録した`codex-worktree artifacts --task-id TASK`の
`target/`へrelease buildします。AGENTS/rulesはmainへの反映後に共有先へ反映されるため、
Codexを再起動して新しいrulesとhook/helperを読み込んでください。

## main Ruleset

正本は`.github/rulesets/main.json`です。対象は`~DEFAULT_BRANCH`で、次を強制します。

- pull request経由の変更
- GitHub Actions App（integration ID `15368`）由来の`required-ci`
- merge前の最新baseに対するCI成功
- 未解決review conversationがないこと
- merge commit方式だけを許可
- force pushとbranch削除の禁止
- bypass actorなし

required review数は0です。個人repositoryで同一actorの形式的なself approvalを要求せず、
review済みhead SHAの確認とrisk-based reviewはエージェントの作業規約（`.codex/AGENTS.md`）で扱います。
この構成だけでは、PR作者が`required-ci` workflow自体を変更する攻撃をGitHub上で完全には
防げません。#24ではworkflow差分を含む固定head SHAを独立reviewし、check名だけでなく実行内容も
確認します。独立したreview identityを用意できる場合は、CODEOWNERSとrequired approvalを再検討します。

## GitHub Free/private profile（`codex-delivery`を使う場合）

この節と次の節は、任意の道具である`codex-delivery`のgateを使う場合の条件です。通常の作業では、
必要なcheckの成功・conflictなし・最新baseを確認して`gh pr merge`でmergeします。

Rulesetを利用できないGitHub Free/private repositoryは、既定のstrict gateを暗黙に緩和しません。
`--gate-mode github-free-private`を明示したcurrent private repositoryだけが低保証profileを使用できます。
receipt v6へmode、risk、decision、riskに応じたreview、Plan版を保存します。新規receiptはPR commentへ内部監査用JSONを投稿しません。
既存v5 receiptは進行中taskの再開時だけ旧ledger comment chainを読み取り専用で検証します。既存v1〜v4 receiptは履歴の読み取り互換に限定し、delivery時はcurrent headのv6再reviewを要求します。

Free/private profileでも固定headで実際に起動したGitHub Actions check、App ID `15368`、GitHubが成功と扱う
`success`・`skipped`・`neutral`、PR identity、最新mainのancestor、review thread、mergeabilityを検証します。
Rulesetの代替としてprivate/default branch/archive/disable/merge/auto-merge設定をlive readbackし、
設定driftや取得不能を拒否します。Ruleset APIの403、404、timeoutはfallback条件ではありません。

hosted/self-hosted CIを意図的に運用しない場合は、Daikiが残存リスクを明示承認したときだけ
`--gate-mode github-free-private-local`を選べます。これはhigh/criticalの`approve-review`専用で、
固定SHAのlocal test・従来必須の独立review・専門review、receipt、上記のrepository/PR/review検証を維持し、
PRのbaseと固定headの双方にworkflow YAMLがない場合だけ`required-ci` check runを要求しません。workflow YAMLがあれば
local modeは選択せず、Rulesetの有無に応じてstrictまたは`github-free-private` modeを使い、YAMLの
`runs-on`に従って通常CIを実行します。CI failureやpendingから自動fallbackしません。

PRのbaseと固定headの双方にworkflow YAMLが存在しない通常のrepositoryでは`--gate-mode local-validation`を選び、公開・非公開を
問わずproduct固有のformat、lint、型検査、test、buildを固定headで実行します。CI不在だけを理由に
human approvalやrisk引き上げを要求しません。workflowが存在するbase/headではこのmodeを拒否し、固定headにGitHub Actions checkが存在する場合は全件の完了と成功系conclusionを要求します。
GitHub-hosted/self-hostedの選択は各jobの`runs-on`をそのまま尊重します。

通常の`github-free-private` profileではGitHubサーバーが直接push、helper外merge、force push、branch削除を拒否しません。
そのため実装内容にかかわらずdelivery riskをhigh/criticalへ引き上げます。ただしdecision requirementは
riskと分離し、根拠を確定できる場合は`record-review`、Daikiだけが決められる事項がある場合だけ
`approve-review`を使います。Rulesetを利用可能になった場合はstrict gateへ戻せます。

## Delivery gate（Issue #24、`codex-delivery`を使う場合）

`codex-delivery`を使う場合、Draft PR作成後は、PRのrepository、base branch、head branch、head SHAを固定し、固定SHAに対する
testとriskに応じたreview（low/mediumはmain agentのself-review、highは独立review、criticalは必要時の専門review）の完了証拠をreceiptへ記録し、
CIとGitHub review状態はdelivery直前にも再取得します。
review後にpushされた場合、以前のreceipt、review、CIを
再利用せず、新しいSHAで最初からやり直します。`review-branch`は読み取り専用であり、receiptの記録と
delivery判断は呼び出し元の専用`codex-delivery` helperが担当します。

修正可能なactionable指摘はmain agentが根拠を確認し、共通root causeごとの1つのbatchで自律修正します。同じ問題が修正後も再発するか、2回続けて受け入れ条件・test・既知指摘に証拠上の進展がない場合は、root cause、実装境界、検証手段を再確認します。その後も同じ問題が続く場合だけblockedとし、無変更retryを続けません。

PRやIssueへ内部監査用のschema JSON、fingerprint、digest chain、round logを投稿しません。PR bodyとcommentは、人間が読む変更概要、判断が必要な論点、検証結果、残存事項に限ります。作業はPlanの有限な受け入れ条件・実装単位・対象経路から目的外へ増殖させません。`codex-delivery`はv6 receiptをprivateなmanaged stateへ保存し、固定SHA、test、review、Plan、decision、gateを検証します。v6のdeliveryはPR comments APIに依存しません。既存v5 receiptだけは進行中taskの再開時に旧ledger comment chainを読み取り専用で検証します。
次の条件が同一SHAで同時に成立した場合だけReady化・merge候補になります。

- workflowで起動したGitHub Actions checkがすべて`success`、`skipped`、`neutral`である
  （cancelled、timed out、failure、pending、判定不能は成功と扱わない）
- actionableな指摘が0件、GitHub review conversationの未解決件数が0件
- PRがopen、baseがdefault branch、headがreceiptのSHAと一致し、merge conflictがない
- branchが最新baseを満たし、strict modeでは実行時点のlive Ruleset gateがrequired CI、PR必須、
  conversation解決、merge-only、force push/branch deletion禁止などの正本と一致する
- 明示したFree/private profileではhigh/criticalのdecision receiptとlive repository identityが一致する

riskはreview深度を決め、decision requirementとは分離します。仕様、既存権限、rollback、検証を確定できる
場合はhigh/criticalでも`record-review`で自律deliveryします。製品判断、scope拡大、追加権限、費用、
不可逆性、重大な残存リスク受容などDaikiだけが決められる場合は、回答後だけ`approve-review`を使います。
技術gateの失敗や不明状態はapprovalで迂回しません。

`codex-delivery`で始めたtaskは、`deliver`と`finish`でReady化、merge、main同期、cleanupまで進めます。
途中で直接の`gh pr merge`へ切り替える場合も、上記のcheck・conflict・最新baseの条件を確認します。merge後は人間用checkoutをmain・cleanに確認し、fetch後の`git merge --ff-only origin/main`だけで同期して
local main=`origin/main`を検証します（`ff-only`はlocal同期の条件であり、Rulesetのmerge methodを
変更するものではありません）。

`finish`はmerge済み、head commitのmain到達性、対象worktreeがmanaged root内、clean、未pushなし、
別taskと競合しないことを証明できた場合だけmanaged cleanupを許可します。失敗、timeout、pending、
dirty、stale、conflict、判定不能時はPR、branch、worktreeを保持します。それ以外のfile・directoryは
`codex-trash put`で退避し、物理削除はDaikiが行う規則に従います。

## 適用

Ruleset変更はrepository全体へ影響するため、Daikiの明示確認後だけ実行します。
今回のIssue #23実装では2026-08-19の依頼を適用承認として記録しています。
ただし、このJSONをcommitしただけではremoteへ適用されません。readbackと`gh ruleset check`が
完了するまでは、remote `main`が保護済みとは扱いません。

適用前に既存設定を保存します。

```sh
gh api repos/Daiki48/dotfiles/rulesets > /tmp/dotfiles-rulesets-before.json
```

同名Rulesetが存在しないことを確認して作成します。

```sh
gh api repos/Daiki48/dotfiles/rulesets \
  --method POST \
  --input .github/rulesets/main.json
```

作成後に返された数値IDを使い、readbackと適用対象を確認します。

```sh
gh api repos/Daiki48/dotfiles/rulesets/<RULESET_ID>
gh ruleset check main --repo Daiki48/dotfiles
```

次が正本と一致しない場合は完了扱いにしません。

- `enforcement=active`
- `bypass_actors=[]`
- `~DEFAULT_BRANCH`だけが対象
- `required-ci`のsourceがGitHub Actions App `15368`
- strict status check、conversation解決、PR必須、merge-only、deletion、non-fast-forward

## 拒否系の確認

ローカルhookを迂回して`main`へのforce pushや削除を実試行してはいけません。
Rulesetのreadbackと`gh ruleset check`でremote設定を確認し、CI失敗や未解決conversationは
使い捨てPRのmergeabilityで確認します。誤設定時に危険な更新が成功し得る試験は行いません。

## ロールバック

Rulesetを削除せず、同じ数値IDを`enforcement=disabled`へ更新します。実行前に現在の
readbackを保存し、Daikiの明示確認を得ます。disabled版のJSONは正本を`/tmp`へコピーして
`enforcement`だけを変更し、差分を確認してから使用します。

```sh
gh api repos/Daiki48/dotfiles/rulesets/<RULESET_ID> \
  --method PUT \
  --input /tmp/main-ruleset-disabled.json
```

復旧後もRulesetを無条件に削除したり、bypass actorを追加したりしません。workflow変更は
通常のrevert PRで戻し、required checkを外す必要がある障害では原因と復旧時刻を記録します。
