# 動画制作環境の導入手順

Claude CodeやCodexとの会話から解説動画を作るための環境を用意する手順です。作り方そのものは共有スキル[`make-video`](../.agents/skills/make-video/SKILL.md)にあります。

## 構成

| 役割 | ツール | 入手元 |
| --- | --- | --- |
| 画面の合成と書き出し | HyperFrames | [heygen-com/hyperframes](https://github.com/heygen-com/hyperframes) |
| 素材の加工と検査 | FFmpeg | ディストリビューションのパッケージ |
| 合成音声 | VOICEVOXエンジン | [VOICEVOX/voicevox_engine](https://github.com/VOICEVOX/voicevox_engine) |

HyperFramesはHTMLで書いた構成をheadless Chromeで1フレームずつ撮り、FFmpegでmp4にします。音声は台本の文章からVOICEVOXで作るため、字幕と口の動きの時刻は発音データから計算でき、文字起こしは使いません。

## 前提

- Node.js 22.19以上
- FFmpegとFFprobe
- Docker(VOICEVOXエンジンの起動に使う)

```shell
node --version
ffmpeg -version
docker info
```

## 作業場所を決める

素材、台本、書き出した動画はこのrepositoryの外に置きます。場所を1行で書いたファイルを用意し、スキルはそれを読みます。場所は`/`で始まる絶対pathで書きます。`~`や相対pathは展開されず、実行した場所の下にディレクトリが作られてしまいます。

```shell
mkdir -p ~/.config/make-video
printf '%s\n' '/<動画の作業ディレクトリの絶対path>' > ~/.config/make-video/workspace
mkdir -p "$(head -n 1 ~/.config/make-video/workspace)/_shared"
```

動画素材は容量を使うため、空きのあるドライブを選びます。HyperFramesのプロジェクトは小さなファイルが少ない構成なので、NTFSのドライブでも書き出せます。

## HyperFrames

インストール作業はなく、`npx`が初回に取得します。先に利用状況の送信を止め、環境を診断します。

```shell
export HYPERFRAMES_SKIP_SKILLS=1 HYPERFRAMES_NO_TELEMETRY=1
npx --yes hyperframes@latest telemetry disable
npx --yes hyperframes@latest doctor
```

`doctor`で必須の項目が通れば使えます。`whisper-cpp`、`TTS (Kokoro)`、`BGM (MusicGen)`は任意の項目で、この構成では不要です。描画用のChromeは最初の書き出しで自動的に取得されます。

### 公式スキルを全体へ入れない

`hyperframes init`は既定で公式スキルを`~/.claude/skills`と`~/.agents/skills`へ書き込みます。`~/.agents/skills`と、`claude`のsetupを実行した環境の`~/.claude/skills`は、このrepositoryへのsymlinkです。そのままでは他者のファイルが公開repositoryへ混ざります。`--skip-skills`か`HYPERFRAMES_SKIP_SKILLS=1`を必ず付けます。

```shell
cd "$(head -n 1 ~/.config/make-video/workspace)"
npx --yes hyperframes@latest init <日付>-<題名> \
  --example blank --non-interactive --skip-skills --skip-transcribe
```

作成されたプロジェクトの`package.json`はHyperFramesの版を固定します。以降はその版で実行すると、同じ構成から同じ動画を再現できます。

### 主なコマンド

```shell
npx --yes hyperframes@<版> check                       # 構成の検査
npx --yes hyperframes@<版> snapshot --at 1,5,10        # 指定した秒の静止画
npx --yes hyperframes@<版> render -o out/<名前>.mp4    # 書き出し
npx --yes hyperframes@<版> docs <topic>                # 構成の書き方
```

## VOICEVOXエンジン

公式のDockerイメージを使います。CPU版で動き、イメージは約4.5GBです。

```shell
docker pull voicevox/voicevox_engine:cpu-latest
docker run -d --name voicevox-engine \
  -p 127.0.0.1:50021:50021 voicevox/voicevox_engine:cpu-latest
curl -s http://127.0.0.1:50021/version
```

エンジンは認証のないHTTPの窓口を開きます。`-p`の先頭の`127.0.0.1:`を外すと他のホストから使えてしまうため、外しません。

2回目以降は作成済みのコンテナを起動し、使い終わったら止めます。

```shell
docker start voicevox-engine
docker stop voicevox-engine
```

収録されている声は次のコマンドで一覧できます。

```shell
curl -s http://127.0.0.1:50021/speakers | jq -r '.[] | "\(.name): \([.styles[].name] | join(" "))"'
```

### クレジットと利用規約

- VOICEVOXは商用・非商用を問わず無料で使えますが、生成した音声の利用にはクレジット表記が必要です。書式は「VOICEVOX:キャラクター名」で、動画の概要欄か動画内に書きます。
- 声ごとに別の利用規約があり、そちらが優先されます。公開する動画で使う前に、その声の規約を読みます。
- 出典: [VOICEVOX ソフトウェア利用規約](https://voicevox.hiroshiba.jp/term/)、[VOICEVOX よくある質問](https://voicevox.hiroshiba.jp/qa/)

## 動作確認

短い動画を1本書き出して確かめます。

1. 作業場所にプロジェクトを作る。
2. VOICEVOXで1文を音声にし、`<audio>`として構成に置く。
3. `check`が通り、`render`がmp4を書き出すことを確かめる。
4. `ffprobe`で映像と音声の両方のストリームがあることを確かめる。

## 更新

- HyperFrames: 新しいプロジェクトは`@latest`で作り、既存プロジェクトは固定した版を使い続けます。
- VOICEVOXエンジン: `docker pull`でイメージを取得し直し、コンテナを作り直します。

## 片付け

```shell
npx --yes hyperframes@latest clean          # HyperFramesが残したキャッシュの確認と削除
docker rm -f voicevox-engine                # コンテナの削除
docker rmi voicevox/voicevox_engine:cpu-latest
```

`npx`自体のキャッシュは`~/.npm/_npx`にあります。
