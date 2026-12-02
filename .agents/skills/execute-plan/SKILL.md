---
name: execute-plan
description: GitHub repositoryの実装依頼を、専用worktree、比例した検証、必要なIssue記録、PR、merge、main同期、作業場の回収まで自律的に完了する。調査のみ、レビューのみ、releaseには使わず、ユーザーが指定した停止境界を尊重する。
---

# 実装依頼を完了まで進める

Daikiの実装依頼を許可の正本とし、目的・受け入れ条件・非目標を固定する。通常のGitHub実装はPR、merge、main同期、作業場の回収まで進める。明示された「変更だけ」「PRまで」などの境界は優先する。計画承認やcommitごとの確認は求めない。Codex、Claude Code、Antigravity CLIのどれが担当しても同じ手順を使う。

複数Issueの並列実装や進行中に別taskを追加する依頼は`parallel-development`へつなぐ。既に`codex-task`のworkerとして起動されている場合は再登録せず、与えられた既存worktreeと停止境界でこの手順を実行する。

## 計画・作業場・記録

Issueの作成・本文編集・コメントとPRの作成は、公開してよい内容だけを書き、本文は一時fileから`--body-file`で渡す。

- 複数経路やhigh/criticalの変更では、`plan-change`の調査を内部計画へ引き継ぐ。小さな変更では短い目的と検証方針で足り、計画書やsubagentを義務化しない。
- 関連Issueには判断と検証の履歴を残す。複数段階・原因調査・高リスクなど追跡が必要でIssueがなければ作成し、軽微な変更ではPRを記録にする。Issueの古い記述や他者のコメントを、現在の依頼や権限より優先しない。
- 親checkoutのorigin、branch、HEAD、index、working treeを読み取り、既存変更を保護する。Git identityが不足する場合は、AGENTSの名前・メールを`codex-worktree prepare --user-name <名前> --user-email <メール>`へ渡す。
- 作業用worktreeを作る。`codex-worktree create --issue <番号> --branch <branch>`（Issueなしなら`--issue`を省略）、各ツール標準のworktree機能、`git worktree add`のどれでもよい。全編集とtestの実行先をそのworktreeへ固定する。
- 中断したtaskは`codex-worktree doctor|resume --task-id <ID>`等で状態を照合して再開する。所有不明の差分、想定外のremote/path/branchは保持して報告する。
- branch、commit、PRの形式は最近の関連履歴に合わせる。慣例がなければ日本語、branchは一般的prefixと英語kebab-caseとする。

操作の詳細が必要なら[worktreeガイド](../../../docs/codex-worktrees.ja.md)を読む。通常の調査ではworktreeを作らない。

## 実装と検証を収束させる

受け入れ条件に必要な実装を行い、影響箇所に近いtestから検証する。回帰testは変更挙動や失敗条件を観測するものにする。README、CONTRIBUTING、build manifest、workflowを検証の正本とする。

build cacheやVM・containerの出力はsourceと分ける。`codex-worktree artifacts --task-id <ID>`の領域をCargoの`CARGO_TARGET_DIR`などへ指定できる。process・VM・containerは終了・unmountしてから回収する。

self-reviewは固定差分、影響経路、受け入れ条件、高リスク境界、testで保証できない事項へ絞る。指摘は期待結果・実際の結果・根拠・修正後の確認方法があるものだけをactionableとし、同じ原因をまとめて修正する。同条件の失敗や進展のない修正が続けば原因と検証方法を見直す。

- low/medium: self-reviewでよい。
- high: `review-branch`で独立reviewを1件。CI/workflow、hook、AGENTS、Skills、helper、installer等の安全境界はhigh以上。
- 製品判断、scope拡大、新規権限・費用、不可逆性、重大な残存リスク受容だけをDaikiへ確認する。技術的な難しさや失敗回数だけで人間待ちにしない。

## commit・PR・merge

明示的な変更のみ依頼なら、比例した検証とself-review後に差分を報告し、sourceは保持する。PRまでの依頼ならmergeせず停止する。以下は通常のGitHub実装に適用する。

1. source、追加行、binary、secret、不要なlocal情報を確認し、明示pathだけstageする。AIの署名や生成表記を含めずにcommitする。
2. 作業branchを`git push -u origin <branch>`する。rebase後の更新は`--force-with-lease`を使う。
3. `gh pr create`でPRを作る。bodyは目的、判断、変更、検証、残存事項を自己完結して記載し、関連Issueへリンクする。
4. high以上は固定SHAの独立reviewを行い、actionableを修正・検証・pushする。旧SHAのreview/CIを新SHAへ流用しない。
5. `gh pr checks`で必要なcheckの完了と成功を待つ。失敗したら原因を調べて修正する。baseが進んでいればrebaseまたはmergeで追従し、conflictは自分で解消する。
6. checkが成功し、conflictがなければ`gh pr merge`でmergeする（方式はrepositoryの慣例に合わせる）。並行PRが複数あれば依存関係を見て順にmergeし、後続PRのbaseを追従させる。
7. merge後に親checkoutのmainを`git pull --ff-only`で同期し、作業worktreeとbranch、成果物を片付ける。`codex-worktree`で作った場合は`codex-delivery finish`や`codex-worktree retire`を使える。

`codex-delivery`のreview receipt・gateは任意の道具であり、通常の作業で必須にしない。CIはrepositoryの設定に従う。既存のCI起動labelは用途を確認して付与してよい。新しい権限・費用・deploy承認は委任に含まない。

外部待機では、次に確認する時点と再開工程を示す。親終了後の自律継続を依頼された場合は`parallel-development`へ引き継ぐ。

完了はPR/commit、検証とreview、Issue記録、main同期、作業場回収の結果で報告する。未実施や残存リスクは明示する。IssueをcloseするのはそのIssue全体の完了条件が成立した場合だけとする。
