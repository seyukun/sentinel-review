# Sentinel Review

[English](../README.md)

**AI writes. Sentinel guards.**

Sentinel Review は、局所的には正しく動く変更でも見落としやすい設計・保守上の問題を検出するツールです。責務の混同、重複実装、不必要な複雑さに着目します。機能ごとに独立したセッションでレビューし、その後に機能をまたぐ設計上の問題を確認することが目標です。Phase 1 では、その土台となるローカルエンジンを実装します。

## GitHub Actions

リポジトリ直下の[レビュー Action](../action.yml) は、ジョブのステップで次のように指定できます。

```yaml
steps:
  - uses: seyukun/sentinel-review@v1
    with:
      base: ${{ github.event.pull_request.base.sha }}
      head: ${{ github.event.pull_request.head.sha }}
      LLM_API_TYPE: ${{ vars.LLM_API_TYPE }}
      LLM_API_URL: ${{ vars.LLM_API_URL }}
      LLM_MODEL_ID: ${{ vars.LLM_MODEL_ID }}
      LLM_API_KEY: ${{ secrets.LLM_API_KEY }}
      LLM_REASONING_EFFORT: ${{ vars.LLM_REASONING_EFFORT }}
      LLM_AGENT_CONCURRENT: ${{ vars.LLM_AGENT_CONCURRENT }}
```

Action のコードと `v1` タグはまだ公開されていません。ここでの `@v1` は公開後の指定例です。両方の Action を含む信頼済みのコミットが公開されていれば、`v1` の代わりに同じコミット SHA を指定できます。

レビューのステップは OpenCode を実行し、`review-file` を出力します。PR への投稿やジョブの追加は行いません。投稿する場合は、結果ファイルを成果物としてアップロードし、別ジョブで[投稿 Action](../publish/action.yml) を呼び出します。

### PR ワークフローの例

次のワークフローを `.github/workflows/sentinel-review.yml` として保存します。GitHub.com の同一リポジトリ内の信頼済み PR が対象で、フォークからの PR はスキップします。`LLM_API_URL` と `LLM_MODEL_ID` はリポジトリ変数（`vars`）に登録するか、`with` に直接記述します。認証が必要な場合は、リポジトリのシークレットに `LLM_API_KEY` を登録します。`LLM_API_TYPE`、`LLM_REASONING_EFFORT`、`LLM_AGENT_CONCURRENT` が未設定または空の場合は、下表の既定値が適用されます。

```yaml
name: Sentinel Review
on: pull_request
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
          LLM_API_TYPE: ${{ vars.LLM_API_TYPE }}
          LLM_API_URL: ${{ vars.LLM_API_URL }}
          LLM_MODEL_ID: ${{ vars.LLM_MODEL_ID }}
          LLM_API_KEY: ${{ secrets.LLM_API_KEY }}
          LLM_REASONING_EFFORT: ${{ vars.LLM_REASONING_EFFORT }}
          LLM_AGENT_CONCURRENT: ${{ vars.LLM_AGENT_CONCURRENT }}
      - id: upload
        uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7
        with:
          name: sentinel-review-${{ github.run_attempt }}-${{ job.check_run_id }}
          path: ${{ steps.review.outputs.review-file }}
          retention-days: 1
          if-no-files-found: error

  publish:
    needs: review
    if: needs.review.outputs.artifact-id != ''
    runs-on: ubuntu-24.04
    permissions:
      pull-requests: write
    steps:
      - id: result
        uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333 # v8
        with:
          artifact-ids: ${{ needs.review.outputs.artifact-id }}
          path: ${{ runner.temp }}/sentinel-result
      - uses: seyukun/sentinel-review/publish@v1
        with:
          pr-number: ${{ github.event.pull_request.number }}
          review-file: ${{ steps.result.outputs.download-path }}/review.json
          github-token: ${{ github.token }}
```

投稿前に PR が開いており、base と head のコミットがレビュー時点と一致することを確認します。PR 差分の変更後側に位置を確認できた指摘は、最大 50 件まで **Files changed** のインラインコメントにします。残りの指摘はレビュー本文に載せます。指摘がない場合や、PR がレビュー時点から更新された場合は投稿しません。

同じ PR の解決済みインラインスレッドから、最初のコメントをレビューの文脈としてモデルに渡します。コードを変更せずに Resolve した指摘も対象です。指摘と履歴が同じファイルを参照している場合だけ、モデルをもう 1 回呼び出し、対象コード・原因・発生条件を一括照合します。文言や行番号だけが異なる指摘は除外し、今回の差分で問題が実質的に変わった場合や判断がつかない場合は残します。照合に失敗した場合は警告を出し、指摘を残します。

履歴の取得にはレビュージョブの `pull-requests: read` が必要です。取得に失敗した場合は警告を出し、履歴なしで続けます。履歴の上限はパスを含めて 1 件 4 KiB、合計 16 KiB です。照合候補の JSON が 64 KiB を超えた場合は、照合を省略して指摘を残します。

### 再利用ワークフロー

2 つのジョブを Sentinel 側に任せる場合は、`pull_request` ワークフローから `jobs.<id>.uses: seyukun/sentinel-review/.github/workflows/review.yml@<ref>` で[再利用ワークフロー](../.github/workflows/review.yml) を呼び出せます。`<ref>` には、このワークフローを含む信頼済みの公開コミット SHA またはタグを指定します。

呼び出し側のジョブには `contents: read` と `pull-requests: write` を付与します。`with` に `LLM_API_URL` と `LLM_MODEL_ID` を指定し、認証が必要な場合は呼び出し側のジョブの `secrets.LLM_API_KEY` でキーを渡します。OpenCode ネイティブ設定を使う場合は、`with.model`、`with.providers`、`secrets.api-key` を必要に応じて指定します。再利用ワークフローも GitHub.com の同一リポジトリ内の PR のみを対象とし、書き込み権限は投稿ジョブだけに割り当てます。

`with.LLM_API_TYPE` と `with.LLM_REASONING_EFFORT` は任意の文字列入力です。`with.LLM_AGENT_CONCURRENT` は任意の数値入力です（正の整数、既定値 `1`）。指定する場合は、引用符を付けずに `LLM_AGENT_CONCURRENT: 2` のように記述します。`with.timeout-seconds` は任意です（数値、既定値 `120`）。

### レビュー Action の入力

API モードでは、`LLM_API_URL` と `LLM_MODEL_ID` をセットで指定します。OpenCode の JSON 設定は Sentinel が自動生成します。OpenCode のネイティブ入力（`model`、`providers`（`{}` も含む）、`api-key`）を使う場合は、`LLM_API_TYPE`、`LLM_API_URL`、`LLM_MODEL_ID`、`LLM_API_KEY`、`LLM_REASONING_EFFORT` を指定しないでください。`LLM_AGENT_CONCURRENT` はどちらのモードでも使えます。

| 入力 | 説明 | 既定値 |
| --- | --- | --- |
| `base` | ベースの Git ref またはコミット SHA | 必須 |
| `head` | レビュー対象の Git ref またはコミット SHA | `HEAD` |
| `LLM_API_TYPE` | `completions`（OpenAI Chat Completions）、`responses`（OpenAI Responses）、`anthropic`（Anthropic Messages API） | API モードで `completions` |
| `LLM_API_URL` | HTTP(S) のベース URL（例: `https://llm.example.com/v1`）またはエンドポイントの完全な URL。末尾は `completions` が `/chat/completions`、`responses` が `/responses`、`anthropic` が `/messages`。クエリ、フラグメント、ユーザー情報は指定不可 | 未設定 |
| `LLM_MODEL_ID` | API に渡すモデル ID（例: `team/reviewer`） | 未設定 |
| `LLM_API_KEY` | GitHub Secrets から渡す API キー。認証が必要な場合のみ指定 | 未設定 |
| `LLM_REASONING_EFFORT` | `none`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`。指定できる段階は API とモデルに依存。`anthropic` では `none` と `minimal` は指定不可。API やモデルが推論レベルの設定に対応していなければ省略 | 上書きなし |
| `LLM_AGENT_CONCURRENT` | 同時に実行するレビューセッション数の上限（正の整数） | `1` |
| `model` | OpenCode の `provider/model`。末尾に `#variant` を指定可能 | ネイティブ設定では必須 |
| `providers` | 接続先やリクエスト設定を含む [OpenCode 公式のプロバイダー定義](https://opencode.ai/docs/providers/)の JSON オブジェクト | `{}` |
| `api-key` | GitHub Secrets から渡すプロバイダーの API キー | 未設定 |
| `timeout-seconds` | OpenCode のレビューセッションごとの実行時間の上限（秒、正の整数） | `120` |
| `format` | 出力形式 | `json` のみ |
| `working-directory` | ワークフローの作業領域から見たレビュー対象リポジトリのパス | `.` |

`LLM_AGENT_CONCURRENT=1` では、差分全体を 1 つのセッションでレビューします。`2` 以上では、ルート直下のファイルを 1 グループ、それ以外を最上位ディレクトリごとに 1 グループとして差分を分けます。指定数を上限として、グループごとに独立したセッションで並行レビューします。差分を分割できない場合は 1 つのセッションでレビューします。

各セッションには担当グループの差分と、共通の解決済みコメント履歴を渡します。ディレクトリをまたぐ変更をまとめて確認する場合は `1` を指定します。結果を 1 つにまとめますが、いずれかのセッションが失敗するとレビュー全体が失敗します。

レビュー Action はアップロード用の `review-file` と、結果をワークフローで直接利用するための `review-json` を出力します。

### 投稿 Action の入力

レビュー成果物の投稿は、別ジョブのステップから `uses: seyukun/sentinel-review/publish@<ref>` で実行できます。

| 入力 | 説明 | 既定値 |
| --- | --- | --- |
| `pr-number` | GitHub の PR 番号 | 必須 |
| `review-file` | ダウンロードしたレビュー結果の JSON ファイルの絶対パス | 必須 |
| `github-token` | `pull-requests: write` 権限を持つ GitHub トークン | 必須 |
| `repository` | `owner/repo` 形式の GitHub リポジトリ | ワークフローのリポジトリ |

## ローカル CLI

安定版の Rust と Cargo、Git 2.45 以降、[公式の OpenCode V2.4.2](https://github.com/anomalyco/opencode/releases/tag/v2.4.2) が必要です。OpenCode は `PATH` に置いてください。このリポジトリから Sentinel をインストールします。

```sh
cargo install --path . --locked
```

同じ名前の環境変数 `LLM_API_URL` と `LLM_MODEL_ID` を設定します。`LLM_API_TYPE`、`LLM_REASONING_EFFORT`、`LLM_AGENT_CONCURRENT` も任意の環境変数として指定できます。認証が必要な場合は、環境変数 `LLM_API_KEY` でキーを渡します。レビュー対象リポジトリで実行します。

```sh
export LLM_API_URL=https://llm.example.com/v1
export LLM_MODEL_ID=team/reviewer
sentinel review --base main
```

OpenCode ネイティブ設定を使う場合は、`--model` と、必要に応じて `--providers` や `SENTINEL_PROVIDER_API_KEY` を指定します。API モード用の環境変数は設定しませんが、`LLM_AGENT_CONCURRENT` は指定できます。

マージベースから head までのコミット済み差分をレビューし、結果を JSON で標準出力に書き出します。空差分なら OpenCode を起動せず `{"findings":[]}` を返します。実行や検証の失敗時は、標準エラー出力に理由を表示し、非ゼロで終了します。指摘の重大度は終了コードに影響しません。OpenCode の実行イベントが 1 MiB に達した場合はエラーになります。並行実行時は、応答本文の合計が 1 MiB を超えた場合もエラーになります。

### 実装方針

1. 2 つの ref をコミットに解決し、サイズ上限付きで差分を取得します。差分が空なら OpenCode を起動せず、指摘なしの結果を返します。
2. 差分全体またはグループごとに `opencode run --standalone` を実行し、標準入力にレビューの指示と差分を渡します。各セッションは専用の一時作業ディレクトリを使い、プロジェクトの設定の自動検出と Agent のツールを無効にします。
3. 結果を Rust で検証し、集約します。実行や検証に失敗した場合は、標準エラー出力に理由を表示し、終了コードを非ゼロにします。

[OpenCode SDK](https://opencode.ai/docs/build/sdk/) と [HTTP クライアント](https://opencode.ai/docs/build/client/) は、TypeScript 向けの `@opencode/sdk` と `@opencode/client` として提供されています。Rust では、サーバーを起動してセッション API を管理する代わりに、[公式 CLI](https://opencode.ai/docs/cli/commands/#run) を使います。CLI の JSONL は実行イベントであり、指摘のスキーマではありません。Sentinel は実行の完了を確認したうえで、応答テキストを取り出して別途検証します。これらのイベント仕様に合わせて、OpenCode のバージョンを固定しています。

ローカルレビューでは指摘の形式を検証し、投稿 Action では GitHub の PR 差分と指摘の位置を照合します。機能境界の検出、機能ごとのセッション、機能横断レビュー、リポジトリ全体の参照、レビュースレッドの自動解決、マージ制御は後続フェーズの範囲です。

### 信頼境界

信頼できるワークフローの入力と Sentinel のコードを使ってください。削除された行を含む Git の差分と、取得できた PR のレビュー履歴を設定したモデルに送信します。そのデータを送信してよいプロバイダーを選んでください。認証情報は URL や `providers` に含めず、`LLM_API_KEY`（ネイティブ設定の場合は `api-key` または `SENTINEL_PROVIDER_API_KEY`）で渡してください。

`providers` の上限は 64 KiB です。選択したプロバイダーの定義だけを使い、レビュー用 Agent と権限ルールは Sentinel が生成します。`{env:...}` と `{file:...}` による置換には対応しません。普段の OpenCode セッションや認証情報は読み込まず、GitHub トークンは OpenCode に渡しません。

作業ディレクトリとツールの制限は、OS レベルのサンドボックスやネットワーク制限ではありません。信頼できない PR を、書き込み権限などの強い権限を持つ認証情報付きでレビューする用途には対応していません。ローカルの Git メタデータと設定、OS 管理下の OpenCode 設定、明示的に選んだプロバイダーは信頼が前提です。

Git のテキスト差分を使い、バイナリパッチやサブモジュール内部の差分は要求しません。128 KiB に達する差分や、UTF-8 として不正な差分は、切り捨てずエラーにします。

## 開発時のチェック

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
