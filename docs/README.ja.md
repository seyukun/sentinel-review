# Sentinel Review

[English](../README.md)

**AI writes. Sentinel guards.**

Sentinel Review は、局所的には正しく動く変更でも見落としやすい設計・保守上の問題を検出するツールです。責務の混同、重複実装、不必要な複雑さに着目します。変更されたフォルダを役割でまとめ、各グループを 1 つ以上の独立したセッションでレビューできます。

## GitHub Actions

リポジトリ直下の[レビュー Action](../action.yml) は、ジョブのステップで次のように指定できます。

```yaml
steps:
  - uses: seyukun/sentinel-review@v1
    with:
      base: ${{ github.event.pull_request.base.sha }}
      head: ${{ github.event.pull_request.head.sha }}
      language: ja
      LLM_API_TYPE: ${{ vars.LLM_API_TYPE }}
      LLM_API_URL: ${{ vars.LLM_API_URL }}
      LLM_MODEL_ID: ${{ vars.LLM_MODEL_ID }}
      LLM_API_KEY: ${{ secrets.LLM_API_KEY }}
      LLM_REASONING_EFFORT: ${{ vars.LLM_REASONING_EFFORT }}
      LLM_MAX_INPUT_TOKENS: ${{ vars.LLM_MAX_INPUT_TOKENS }}
      LLM_MAX_OUTPUT_TOKENS: ${{ vars.LLM_MAX_OUTPUT_TOKENS }}
      LLM_AGENT_CONCURRENT: ${{ vars.LLM_AGENT_CONCURRENT }}
      LLM_AGENT_TIMEOUT_SECONDS: ${{ vars.LLM_AGENT_TIMEOUT_SECONDS }}
```

Action のコードと `v1` タグはまだ公開されていません。ここでの `@v1` は公開後の指定例です。両方の Action を含む信頼済みのコミットが公開されていれば、`v1` の代わりに同じコミット SHA を指定できます。

レビューのステップは OpenCode を実行し、`review-file` を出力します。PR への投稿やジョブの追加は行いません。投稿する場合は、結果ファイルを成果物としてアップロードし、別ジョブで[投稿 Action](../publish/action.yml) を呼び出します。

### PR ワークフローの例

次のワークフローを `.github/workflows/sentinel-review.yml` として保存します。GitHub.com の同一リポジトリ内の信頼済み PR が対象で、フォークからの PR はスキップします。`LLM_API_URL` と `LLM_MODEL_ID` はリポジトリ変数（`vars`）に登録するか、`with` に直接記述します。認証が必要な場合は、リポジトリのシークレットに `LLM_API_KEY` を登録します。例にある他のリポジトリ変数は任意です。未設定または空の場合は、下表の既定値が適用されます。

```yaml
name: Sentinel Review
on: pull_request
concurrency:
  group: sentinel-review-${{ github.event.pull_request.number }}
  cancel-in-progress: false
jobs:
  review:
    if: >-
      github.server_url == 'https://github.com' &&
      github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-24.04
    permissions:
      contents: read
      pull-requests: read
    outputs:
      artifact-id: ${{ steps.upload.outputs.artifact-id }}
    steps:
      - name: Check out pull request
        uses: actions/checkout@d23441a48e516b6c34aea4fa41551a30e30af803
        with:
          ref: ${{ github.event.pull_request.head.sha }}
          fetch-depth: 0
          persist-credentials: false
      - id: review
        uses: seyukun/sentinel-review@v1
        with:
          base: ${{ github.event.pull_request.base.sha }}
          head: ${{ github.event.pull_request.head.sha }}
          language: ja
          LLM_API_TYPE: ${{ vars.LLM_API_TYPE }}
          LLM_API_URL: ${{ vars.LLM_API_URL }}
          LLM_MODEL_ID: ${{ vars.LLM_MODEL_ID }}
          LLM_API_KEY: ${{ secrets.LLM_API_KEY }}
          LLM_REASONING_EFFORT: ${{ vars.LLM_REASONING_EFFORT }}
          LLM_MAX_INPUT_TOKENS: ${{ vars.LLM_MAX_INPUT_TOKENS }}
          LLM_MAX_OUTPUT_TOKENS: ${{ vars.LLM_MAX_OUTPUT_TOKENS }}
          LLM_AGENT_CONCURRENT: ${{ vars.LLM_AGENT_CONCURRENT }}
          LLM_AGENT_TIMEOUT_SECONDS: ${{ vars.LLM_AGENT_TIMEOUT_SECONDS }}
      - id: upload
        uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7
        with:
          name: sentinel-review-${{ github.run_attempt }}-${{ job.check_run_id }}
          path: ${{ steps.review.outputs.review-file }}
          retention-days: 1
          if-no-files-found: error

  publish:
    needs: review
    if: >-
      github.server_url == 'https://github.com' &&
      github.event.pull_request.head.repo.full_name == github.repository &&
      !cancelled()
    runs-on: ubuntu-24.04
    permissions:
      contents: write
      pull-requests: write
    steps:
      - id: result
        if: needs.review.outputs.artifact-id != ''
        uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8
        with:
          artifact-ids: ${{ needs.review.outputs.artifact-id }}
          path: ${{ runner.temp }}/sentinel-result
      - uses: seyukun/sentinel-review/publish@v1
        with:
          pr-number: ${{ github.event.pull_request.number }}
          review-file: ${{ steps.result.outputs.download-path != '' && format('{0}/review.json', steps.result.outputs.download-path) || '' }}
          base: ${{ github.event.pull_request.base.sha }}
          head: ${{ github.event.pull_request.head.sha }}
          github-token: ${{ github.token }}
```

対象の PR では、ワークフローがキャンセルされていなければ、レビュージョブが失敗したりスキップされたりしても投稿ジョブは実行されます。成果物がない場合は、固定した base と head のコミットを使って Outdated スレッドの Resolve だけを行います。ダウンロードに失敗した場合や成果物が不正な場合は、投稿ジョブが失敗します。

投稿 Action は、PR が開いており、現在の base と head が固定したコミットと一致することを確認します。**Sentinel Review** の見出しの下には件数表が 1 つあり、絵文字付きのタグをアルファベット順に並べ、列見出しに Shields.io の重大度バッジ、最終行に **Total (N)** を表示します。件数は右揃えで、0 件は `—`、1 件以上の Critical と High は太字で表示します。重複を除いた新規指摘は、インラインに載らない分もすべて集計します。PR 差分の変更後側に位置を確認できた指摘は、最大 50 件まで **Files changed** のインラインコメントにします。指摘がない場合や、PR がレビュー時点から更新された場合は投稿しません。

OpenCode が実行中に報告したトークン使用量を合算し、値が取得できた場合は表の下に表示します。**Input** はキャッシュされていない入力、**Cache** はキャッシュの読み取りと書き込みの合計、**Output** は可視出力と推論の合計です。新しい指摘がなければ、使用量だけでレビューを投稿することはありません。

インラインコメントでは、問題を伝える短い Markdown の `##` 見出しに続けて、`🐛 Bug | High` のように概要と同じタグの絵文字と重大度の色を使ったバッジを 1 つ表示します。その後に、差分の根拠とともに原因と影響を説明します。修正案があれば、最後に **Suggestion:** を表示します。タグは Bug、Security、Performance、Design、Maintainability、Readability、Test、Style、Other の 9 種類です。

インラインの **Suggestion:** が変更後側の同じ差分ハンク内にある連続した行（1 行以上）を置き換える場合、コードを確認して GitHub の **Commit suggestion** から PR ブランチに直接適用できます。そのブランチを編集する権限が必要ですが、Sentinel の追加設定は不要です。修正案は自動では適用されません。既存コメントでは、修正案の対象がコメントの行範囲と完全に一致する必要があります。直接適用できる形式にできない場合は、安全に表示できる修正案を通常のコードブロックで示します。

`title` と `description` の書き方は、同梱した [i-have-adhd の `SKILL.md` 原文](../vendor/i-have-adhd/SKILL.md)をモデルに渡して参照させます。[配布元のコミット `723af7d`](https://github.com/ayghri/i-have-adhd/blob/723af7d9afaf43eb871dbcce6129e2bf80de90d5/skills/i-have-adhd/SKILL.md)の本文を使用するため、ランナーにスキルを別途インストールする必要はありません。

[Ponytail Review](../vendor/ponytail/skills/ponytail-review/SKILL.md) は差分から何を指摘するかの判断に、[Ponytail](../vendor/ponytail/skills/ponytail/SKILL.md) は安全に直せる最小限の修正案に使います。両方とも [Ponytail v5.1.0（`9cc65d0`）](https://github.com/DietrichGebert/ponytail/tree/9cc65d03aa2da1db7121b912d03596409ee340b8) の原文を同梱しています。指摘の文章は `language` の指定に従います。

最初のレビューは既存コメントを含めず、差分だけで行います。その後、新しい指摘を、同じファイルの変更後側で行範囲が重なる非 Outdated のインラインスレッドとモデルで照合します。文言が違っても同じ問題なら再投稿しません。新しい指摘が役立つ訂正や情報を加えるときは、未解決で返信のない Sentinel 自身のコメントを更新できます。解決済みスレッドと一致する指摘も再投稿せず、別の問題や判断がつかない指摘は残します。照合に失敗した場合や上限を超えた場合は警告を出し、指摘を残します。

モデルは、Sentinel 自身の未解決かつ非 Outdated のインラインスレッドについても、Resolve を提案できます。返信がなく、元のレビュー対象コミットから現在の PR の head までの差分で、スレッドと重なるハンクに具体的な修正がある場合に限ります。同じファイルに、行範囲が重なる新規指摘や行番号のない新規指摘があれば、Resolve しません。投稿ジョブは Resolve の直前に PR とスレッドの最新状態を再確認します。判断がつかなければ未解決のまま残します。

Outdated になった Sentinel 自身の未解決インラインスレッドは、新しい指摘や成果物がなくても、返信の有無にかかわらず Resolve します。解決済みにした会話は残ります。スレッドの取得にはレビュージョブの `pull-requests: read` が必要です。投稿ジョブには、投稿・編集用の `pull-requests: write` と、Resolve 用の `contents: write` が必要です。1 回の実行で、コメントの編集とスレッドの Resolve はそれぞれ最大 50 件です。

### PR コメントからレビューを依頼する

`issue_comment` で起動するには、ワークフローをデフォルトブランチに置く必要があります。GitHub.com で、同じリポジトリ内のオープンな PR（ドラフトを含む）の **Conversation** タブに、新しいコメントとして `/sentinel review` を投稿します。前後の空白を除いたコメント全文がコマンドと完全に一致する必要があります。リポジトリの実効権限が `write`、`maintain`、`admin` のいずれかである人だけがレビューを起動できます。

コメントからのレビューでは、実行開始時に PR の現在の base と head を取得して固定し、Git のマージベースから head までの差分全体をレビューします。同じ PR の自動レビューとコメントからのレビューは同時に実行されません。重複の扱いは自動レビューと同じで、新しい指摘がなければ新しいレビューは投稿しません。進行状況はリポジトリの **Actions** タブで確認できます。

[自己レビューワークフロー](../.github/workflows/sentinel-review.yml)を他のリポジトリで使う場合は、Sentinel 自体をチェックアウトするステップを省き、公開後の `seyukun/sentinel-review@v1` と `seyukun/sentinel-review/publish@v1` を使います。検証済みの PR 番号は `pr-number` として両方の Action に渡します。

### レビュー Action の入力

API モードでは、`LLM_API_URL` と `LLM_MODEL_ID` をセットで指定します。OpenCode の JSON 設定は Sentinel が自動生成します。OpenCode のネイティブ入力（`model`、`providers`（`{}` も含む）、`api-key`）を使う場合は、`LLM_API_TYPE`、`LLM_API_URL`、`LLM_MODEL_ID`、`LLM_API_KEY`、`LLM_REASONING_EFFORT`、`LLM_MAX_INPUT_TOKENS`、`LLM_MAX_OUTPUT_TOKENS` を指定しないでください。`LLM_AGENT_CONCURRENT` と `LLM_AGENT_TIMEOUT_SECONDS` はどちらのモードでも使えます。

| 入力 | 説明 | 既定値 |
| --- | --- | --- |
| `base` | ベースの Git ref またはコミット SHA | 必須 |
| `head` | レビュー対象の Git ref またはコミット SHA | `HEAD` |
| `pr-number` | 現在のリポジトリの PR 番号（正の整数）。既存のレビュースレッドの取得に使用 | `github.event.pull_request.number`（なければ未設定） |
| `language` | レビュー本文の言語。`ja` は日本語、`en` は英語 | モデルが選択 |
| `LLM_API_TYPE` | `completions`（OpenAI Chat Completions）、`responses`（OpenAI Responses）、`anthropic`（Anthropic Messages API） | API モードで `completions` |
| `LLM_API_URL` | HTTP(S) のベース URL（例: `https://llm.example.com/v1`）またはエンドポイントの完全な URL。末尾は `completions` が `/chat/completions`、`responses` が `/responses`、`anthropic` が `/messages`。クエリ、フラグメント、ユーザー情報は指定不可 | 未設定 |
| `LLM_MODEL_ID` | API に渡すモデル ID（例: `team/reviewer`） | 未設定 |
| `LLM_API_KEY` | GitHub Secrets から渡す API キー。認証が必要な場合のみ指定 | 未設定 |
| `LLM_REASONING_EFFORT` | `none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`。指定できる段階は API とモデルに依存。`anthropic` では `none` と `minimal` は指定不可。API やモデルが推論レベルの設定に対応していなければ省略 | 上書きなし |
| `LLM_MAX_INPUT_TOKENS` | API モードでの入力トークン上限と入出力で共有するコンテキストウィンドウ | OpenCode の既定値 |
| `LLM_MAX_OUTPUT_TOKENS` | API モードでの 1 リクエストあたりの出力トークン上限 | OpenCode の既定値 |
| `LLM_AGENT_CONCURRENT` | 同時に実行するレビューセッション数の上限（正の整数） | `1` |
| `LLM_AGENT_TIMEOUT_SECONDS` | OpenCode の 1 セッションあたりの制限時間（秒、正の整数）。未設定または空の場合は旧入力の `timeout-seconds` を使用 | `120` |
| `model` | OpenCode の `provider/model`。末尾に `#variant` を指定可能 | ネイティブ設定では必須 |
| `providers` | 接続先やリクエスト設定を含む [OpenCode 公式のプロバイダー定義](https://opencode.ai/docs/providers/)の JSON オブジェクト | `{}` |
| `api-key` | GitHub Secrets から渡すプロバイダーの API キー | 未設定 |
| `format` | 出力形式 | `json` のみ |
| `working-directory` | ワークフローの作業領域から見たレビュー対象リポジトリのパス | `.` |

トークン上限は半角数字で正の十進整数を指定します。末尾に `K` または `k`（1,000 倍）、`M` または `m`（1,000,000 倍）を付けられます。たとえば `128K` は 128,000 トークン、`1M` は 1,000,000 トークンです。片方だけでも指定できます。未設定または空の場合は、該当項目に OpenCode の上限が適用されます。カタログにないカスタムモデルでは、既定でコンテキストウィンドウは 200,000 トークン、出力上限は 32,000 トークン、入力の個別上限は未指定です。

`LLM_MAX_INPUT_TOKENS` には、モデルの公称コンテキストウィンドウの大きさをそのまま指定します。この値は OpenCode の入力上限と、入出力で共有するコンテキストウィンドウの両方に設定されるため、入出力の上限を同時に使い切れるとは限りません。OpenCode V2.4.2 はコンテキストの空きに応じてリクエストする出力トークン数を調整し、最大 256,000 トークンに制限します。プロバイダーやモデルによっては、さらに低い上限が適用されます。Sentinel はトークン数の管理を OpenCode に任せます。これらの設定は差分の分割やレビューのタイムアウトには影響しません。

複数のフォルダに変更がある場合、変更ファイルのパスと差分の短い抜粋をモデルに 1 回渡して、責務が同じフォルダをまとめます。`src/ui` と `src/api` のように、同じ親フォルダの下も分けられます。ルート直下のファイルは、分類前に 1 つにまとめます。変更が 1 フォルダだけなら、分類のためのモデル呼び出しは省きます。

すべての変更フォルダが重複なく割り当てられているかを検証し、分類に失敗した場合はフォルダごとにグループを作ります。差分が 24 KiB を超えるグループは、1 セッションあたり 24 KiB を目安にファイル単位で分割します。この目安は固定です。役割を混ぜたりファイルの差分を切り捨てたりせず、差分全体をレビュー対象にします。1 ファイルの差分が 24 KiB を超える場合はそのファイルだけをレビューしますが、プロバイダーの上限に達することがあります。

各 OpenCode レビューセッションは独立しており、担当の差分だけを受け取ります。`LLM_AGENT_CONCURRENT` は同時実行数の上限です。既定値の `1` ではセッションを順番に、`2` では最大 2 セッションを並行して実行します。差分を安全に分けられない場合や、いずれかのレビューが失敗した場合はエラーになります。

レビュー Action は指摘とスレッドへの対応案を含む `review-file` と、投稿前の指摘一覧である `review-json` を出力します。投稿ジョブは現在のスレッドを確認してから、投稿・編集・Resolve を行います。

### 投稿 Action の入力

レビュー成果物の投稿や Outdated スレッドだけの Resolve は、別ジョブのステップから `uses: seyukun/sentinel-review/publish@<ref>` で実行できます。`review-file` が未指定または空なら、`base` と `head` の両方が必須です。空でない `review-file` が指定されていれば `base` と `head` は使いません。

| 入力 | 説明 | 既定値 |
| --- | --- | --- |
| `pr-number` | GitHub の PR 番号 | 必須 |
| `review-file` | ダウンロードしたレビュー結果の JSON ファイルの絶対パス | 未設定 |
| `base` | 固定した PR のベースコミットの完全な SHA（16 進数 40 桁または 64 桁） | 未設定 |
| `head` | 固定した PR のヘッドコミットの完全な SHA（16 進数 40 桁または 64 桁） | 未設定 |
| `github-token` | 投稿・編集用の `pull-requests: write` と、スレッドの Resolve 用の `contents: write` を持つ GitHub トークン | 必須 |
| `repository` | `owner/repo` 形式の GitHub リポジトリ | ワークフローのリポジトリ |

## ローカル CLI

安定版の Rust と Cargo、Git 2.45 以降、[公式の OpenCode V2.4.2](https://github.com/anomalyco/opencode/releases/tag/v2.4.2) が必要です。OpenCode は `PATH` に置いてください。このリポジトリから Sentinel をインストールします。

```sh
cargo install --path . --locked
```

同じ名前の環境変数 `LLM_API_URL` と `LLM_MODEL_ID` を設定します。`LLM_API_TYPE`、`LLM_REASONING_EFFORT`、`LLM_AGENT_CONCURRENT` も任意の環境変数として指定できます。認証が必要な場合は、環境変数 `LLM_API_KEY` でキーを渡します。トークン上限は、`--llm-max-input-tokens` と `--llm-max-output-tokens`、または対応する環境変数 `LLM_MAX_INPUT_TOKENS` と `LLM_MAX_OUTPUT_TOKENS` で個別に指定できます。フラグの値は環境変数より優先されます。レビュー対象リポジトリで実行します。

```sh
export LLM_API_URL=https://llm.example.com/v1
export LLM_MODEL_ID=team/reviewer
sentinel review --base main --language ja --llm-max-input-tokens 1M --llm-max-output-tokens 128K
```

`--language ja`、`--language en`、または環境変数 `SENTINEL_LANGUAGE` で言語を指定できます。対象は指摘の見出し・説明・根拠です。修正案のコード、JSON のキー、分類・重大度ラベル、ファイルパスは翻訳しません。

セッションの制限時間は `--llm-agent-timeout-seconds` または環境変数 `LLM_AGENT_TIMEOUT_SECONDS` で指定できます。旧フラグの `--timeout-seconds` も使えます。新しい環境変数が未設定または空の場合は、旧環境変数の `SENTINEL_TIMEOUT_SECONDS` を使います。

OpenCode ネイティブ設定を使う場合は、`--model` と、必要に応じて `--providers` や `SENTINEL_PROVIDER_API_KEY` を指定します。API モード用のフラグと環境変数は指定しませんが、`LLM_AGENT_CONCURRENT` と `LLM_AGENT_TIMEOUT_SECONDS` は指定できます。

マージベースから head までのコミット済み差分をレビューし、結果を JSON で標準出力に書き出します。空差分では最初のレビューを省略し、`{"findings":[]}` を返します。PR の成果物を作る場合は、元のコメントから関連する変更があれば修正済みかどうかを判定します。実行や検証の失敗時は、標準エラー出力に理由を表示し、非ゼロで終了します。指摘の重大度は終了コードに影響しません。

### 実装方針

1. 2 つの ref をコミットに解決し、サイズ上限付きで差分を取得します。差分が空なら OpenCode を起動せず、指摘なしの結果を返します。
2. レビュー対象のフォルダを役割でまとめ、大きなグループはファイル単位で分割します。プロジェクト設定の自動検出を無効にした一時作業ディレクトリで、独立した各レビューセッションに指示と担当差分を渡します。
3. Agent はローカルの OpenCode ツール `sentinel_submit_review` に担当範囲の指摘を提出します。ツールは受領通知だけを返します。提出データには、分類・重大度のラベル、見出し、説明、任意の修正案と、ファイル・行番号・根拠の情報を型付きの項目として含めます。Agent が使えるツールはこれだけで、シェル、ファイル、GitHub にアクセスするためのツールはありません。
4. 提出内容を Rust で検証し、集約します。レビュー成果物の各指摘は、従来どおりフラットな JSON 形式で保存します。実行や検証に失敗した場合は、標準エラー出力に理由を表示し、終了コードを非ゼロにします。

モデルと API はツール呼び出しに対応している必要があります。グループ分けの計画とスレッドの照合では、引き続き [OpenCode CLI](https://opencode.ai/docs/cli/commands/#run) の応答テキストを使います。実行イベントが 1 MiB に達した場合や、全担当範囲の提出内容の合計が 1 MiB を超えた場合はエラーになります。

レビューでは指摘の形式と、そのセッションに割り当てたファイルかどうかを確認します。投稿 Action では GitHub の PR 差分と指摘の位置を照合します。グループ間の専用レビュー、リポジトリ全体の参照、マージ制御は後続フェーズの範囲です。

### 信頼境界

信頼できるワークフローの入力と Sentinel のコードを使ってください。レビューでは、削除された行を含む Git の差分を設定したモデルに送信します。照合では、新しい指摘と、行範囲が重なる候補スレッドの先頭コメントを送信します。修正済みかどうかの判定では、候補スレッドの先頭コメントと、元のレビュー対象コミットから現在の head までの当該ファイルの差分を送信します。そのデータを送信してよいプロバイダーを選んでください。認証情報は URL や `providers` に含めず、`LLM_API_KEY`（ネイティブ設定の場合は `api-key` または `SENTINEL_PROVIDER_API_KEY`）で渡してください。

`providers` の上限は 64 KiB です。選択したプロバイダーの定義だけを使い、レビュー用 Agent と権限ルールは Sentinel が生成します。`{env:...}` と `{file:...}` による置換には対応しません。普段の OpenCode セッションや認証情報は読み込まず、GitHub トークンは OpenCode に渡しません。

作業ディレクトリとツールの制限は、OS レベルのサンドボックスやネットワーク制限ではありません。信頼できない PR を、書き込み権限などの強い権限を持つ認証情報付きでレビューする用途には対応していません。ローカルの Git メタデータと設定、OS 管理下の OpenCode 設定、明示的に選んだプロバイダーは信頼が前提です。

Git のテキスト差分を使い、バイナリパッチやサブモジュール内部の差分は要求しません。512 KiB に達する差分や、UTF-8 として不正な差分は、切り捨てずエラーにします。

## 開発時のチェック

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
