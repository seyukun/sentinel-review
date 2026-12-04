# Sentinel Review

[日本語](docs/README.ja.md)

**AI writes. Sentinel guards.**

Sentinel Review catches design and maintenance problems that are easy to miss in a locally correct change: blurred responsibilities, duplicate implementations, and unnecessary complexity. It can group changed folders by role and review each group in one or more isolated sessions.

## GitHub Actions

Use the repository's root [review action](action.yml) in a job's `steps`:

```yaml
steps:
  - uses: seyukun/sentinel-review@v1
    with:
      base: ${{ github.event.pull_request.base.sha }}
      head: ${{ github.event.pull_request.head.sha }}
      language: en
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

The actions and the `v1` tag have not been published yet. Use `@v1` after publication, or replace `v1` with a trusted, published commit SHA that contains both actions.

The review step runs OpenCode and outputs `review-file`. It does not post to the PR or create another job. To post the review, upload the file as an artifact and call the [publish action](publish/action.yml) in a separate job.

### PR workflow example

Save this workflow as `.github/workflows/sentinel-review.yml`. It is intended for trusted same-repository PRs on GitHub.com and skips fork PRs. Set `LLM_API_URL` and `LLM_MODEL_ID` as repository variables (`vars`), or write their values directly in `with`. If the API requires authentication, add the `LLM_API_KEY` repository secret. The other repository variables shown are optional; leave them unset or empty to use the defaults below.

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
          language: en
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

For these PRs, the publish job runs even if the review job fails or is skipped, unless the workflow is cancelled. Without an artifact, it uses the pinned base and head commits for Outdated cleanup only. A failed download or invalid artifact still fails the publish job.

The publisher checks that the PR is open and that its base and head commits still match the pinned commits. Under **Sentinel Review**, a single table lists tags alphabetically with their emoji, uses Shields.io severity badges as column headers, and ends with a **Total (N)** row. Counts are right-aligned, with `—` for zero and bold nonzero Critical and High counts. The table counts all new findings after duplicate checks, including findings without an inline comment. Up to 50 findings with verified positions on the head side of the PR diff become inline comments in **Files changed**. Empty or out-of-date results do not create a review.

The overview sums the token counts reported by OpenCode across the run: **Input** (uncached input), **Cache** (cache reads plus writes), and **Output** (visible output plus reasoning). The usage line appears below the table when counts are available. Token usage alone does not create a review when there are no new findings.

Each inline comment starts with a short Markdown `##` heading, followed by one badge with the same tag emoji and severity color as the summary (such as `🐛 Bug | High`). The explanation describes the cause and impact with evidence from the patch. When a fix is suggested, **Suggestion:** comes last. Tags are Bug, Security, Performance, Design, Maintainability, Readability, Test, Style, and Other.

When an inline **Suggestion:** replaces one or more contiguous lines in a single head-side diff hunk, review the code and use GitHub's **Commit suggestion** to apply it directly to the PR branch. You need permission to edit that branch; no extra Sentinel settings are needed. Sentinel does not apply changes automatically. A suggestion in an existing comment must match its exact line range. If an inline suggestion cannot be made apply-ready, Sentinel shows a regular code block if the code is safe to display.

Sentinel passes the original [i-have-adhd `SKILL.md`](vendor/i-have-adhd/SKILL.md) to the model as a writing reference for `title` and `description`. The bundled copy is from [upstream commit `723af7d`](https://github.com/ayghri/i-have-adhd/blob/723af7d9afaf43eb871dbcce6129e2bf80de90d5/skills/i-have-adhd/SKILL.md) and works without a separate installation on the runner.

[Ponytail Review](vendor/ponytail/skills/ponytail-review/SKILL.md) guides which findings to report from the diff, and [Ponytail](vendor/ponytail/skills/ponytail/SKILL.md) guides the smallest safe fix. Sentinel bundles both originals from [Ponytail v5.1.0 (`9cc65d0`)](https://github.com/DietrichGebert/ponytail/tree/9cc65d03aa2da1db7121b912d03596409ee340b8). The finding text follows the selected `language`.

Sentinel first reviews the diff without existing comments. It then uses the model to compare fresh findings with non-Outdated inline threads whose line ranges overlap on the head side of the same file. Only the same issue counts as a match. A reworded repeat is skipped. If the new finding adds a useful correction, the publisher can edit an open Sentinel comment with no replies. A matching resolved thread still suppresses a repeat. Different or uncertain findings are kept. If comparison fails or exceeds its input limits, Sentinel warns and keeps the findings.

The model can also propose resolving an open, non-Outdated inline thread owned by Sentinel if it has no replies and the file diff from the comment's original reviewed commit to the current PR head shows a concrete fix in an overlapping hunk. A fresh finding with an overlapping range or no line number in that file blocks the resolution. The publisher rechecks the PR and live thread before resolving it. If the fix is uncertain, the thread stays open.

Independently, the publisher resolves open Outdated inline threads owned by Sentinel, including threads with replies, even when there are no new findings or no artifact. Resolved discussions remain visible. The review job needs `pull-requests: read` for thread lookup. The publish job needs `pull-requests: write` to post and edit comments and `contents: write` to resolve threads. Each run can edit up to 50 comments and resolve up to 50 threads total.

### Request a review from a PR comment

The `issue_comment` trigger requires the workflow to be on the default branch. On GitHub.com, post `/sentinel review` as a new comment in the **Conversation** tab of an open, same-repository PR (drafts included). The entire comment must match the command exactly after trimming surrounding whitespace. Only humans with effective `write`, `maintain`, or `admin` access to the repository can trigger a review.

For a comment request, Sentinel fetches and pins the PR's base and head when the run starts. It reviews the full PR diff from their Git merge base to the head. Comment-triggered and automatic reviews for the same PR run one at a time. Duplicate handling stays the same, and no new review is posted if there are no new findings. Follow progress in the repository's **Actions** tab.

To adapt the [self-review workflow](.github/workflows/sentinel-review.yml), omit the steps that check out Sentinel itself and use `seyukun/sentinel-review@v1` and `seyukun/sentinel-review/publish@v1` once published. Pass the validated PR number to both actions as `pr-number`.

### Review action inputs

In API mode, set `LLM_API_URL` and `LLM_MODEL_ID` together. Sentinel generates the OpenCode JSON configuration automatically. Leave `LLM_API_TYPE`, `LLM_API_URL`, `LLM_MODEL_ID`, `LLM_API_KEY`, `LLM_REASONING_EFFORT`, `LLM_MAX_INPUT_TOKENS`, and `LLM_MAX_OUTPUT_TOKENS` unset when using native OpenCode inputs (`model`, `providers` including `{}`, or `api-key`). `LLM_AGENT_CONCURRENT` and `LLM_AGENT_TIMEOUT_SECONDS` work in both modes.

| Input | Description | Default |
| --- | --- | --- |
| `base` | Base Git ref or commit SHA | Required |
| `head` | Head Git ref or commit SHA | `HEAD` |
| `pr-number` | Positive PR number in the current repository, used to look up existing review threads | `github.event.pull_request.number` if present; otherwise unset |
| `language` | Language of generated review text: `en` (English) or `ja` (Japanese) | Model choice |
| `LLM_API_TYPE` | `completions` (OpenAI Chat Completions), `responses` (OpenAI Responses), or `anthropic` (Anthropic Messages API) | `completions` in API mode |
| `LLM_API_URL` | HTTP(S) base URL (for example, `https://llm.example.com/v1`) or a full endpoint URL ending in `/chat/completions` for `completions`, `/responses` for `responses`, or `/messages` for `anthropic`. No query, fragment, or user info. | Unset |
| `LLM_MODEL_ID` | Model ID sent to the API (for example, `team/reviewer`) | Unset |
| `LLM_API_KEY` | API key from GitHub Secrets, only if authentication is required | Unset |
| `LLM_REASONING_EFFORT` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`. Supported levels depend on the API and model. `none` and `minimal` are invalid for `anthropic`. Omit this input if the API or model does not support setting reasoning effort. | No override |
| `LLM_MAX_INPUT_TOKENS` | Input token limit and shared context window in API mode | OpenCode defaults |
| `LLM_MAX_OUTPUT_TOKENS` | Output token limit per request in API mode | OpenCode default |
| `LLM_AGENT_CONCURRENT` | Maximum number of concurrent review sessions (positive integer) | `1` |
| `LLM_AGENT_TIMEOUT_SECONDS` | Timeout per OpenCode session in seconds (positive integer). Falls back to the legacy `timeout-seconds` input if unset or empty. | `120` |
| `model` | Native OpenCode `provider/model`, optionally with `#variant` | Required in native mode |
| `providers` | Native [OpenCode provider definitions](https://opencode.ai/docs/providers/) as a JSON object, including custom endpoints and request settings | `{}` |
| `api-key` | Provider API key from GitHub Secrets | Unset |
| `format` | Output format | `json` (only supported value) |
| `working-directory` | Path to the repository to review, relative to the workflow workspace | `.` |

Use a positive integer written in ASCII digits, optionally followed by `K` or `k` (×1,000) or `M` or `m` (×1,000,000). For example, `128K` is 128,000 tokens and `1M` is 1,000,000 tokens. You can set either option on its own; leave it unset or empty to preserve OpenCode's default for that field. For a custom model without a catalog entry, OpenCode defaults to a 200,000-token context window, a 32,000-token output limit, and no explicit input limit.

Use the model's advertised context window as-is for `LLM_MAX_INPUT_TOKENS`. This value sets both the OpenCode input limit and the shared input/output window, so the input and output maxima may not be usable at the same time. OpenCode V2.4.2 adjusts the requested output for the remaining context and caps it at 256,000 tokens. The provider and model can enforce lower limits. Sentinel delegates token budgeting to OpenCode; these settings do not change patch batching or review timeouts.

When the diff touches multiple folders, Sentinel asks the model once to group them by responsibility, using changed file paths and short samples from the diff. It can separate nested folders such as `src/ui` and `src/api`. Files at the repository root start as one group. A change to just one folder skips the grouping call.

Sentinel checks that the plan covers every changed folder exactly once. If planning fails, each changed folder becomes its own group. Sentinel splits groups larger than 24 KiB into whole-file batches, with a fixed target of 24 KiB of patch text per session. The batches cover the entire diff without mixing roles or truncating files. A single file whose patch exceeds 24 KiB is reviewed alone and may still exceed the provider's limit.

Each independent OpenCode review session receives only its assigned patch. `LLM_AGENT_CONCURRENT` controls how many sessions run at once: the default `1` runs them in sequence, and `2` runs up to two at a time. If the diff cannot be split safely or a review session fails, Sentinel reports an error.

The review action exposes `review-file` for the findings and proposed thread actions, and `review-json` for the fresh findings before publication. The publish job uses the current threads to decide what to post, edit, or resolve.

### Publish action inputs

Call `seyukun/sentinel-review/publish@<ref>` in a separate job to publish an artifact or run Outdated cleanup alone. If `review-file` is omitted or empty, both `base` and `head` are required. They are ignored when `review-file` is provided and nonempty.

| Input | Description | Default |
| --- | --- | --- |
| `pr-number` | GitHub pull request number | Required |
| `review-file` | Absolute path to the downloaded review artifact JSON | Unset |
| `base` | Full SHA of the pinned PR base commit (40 or 64 hex digits) | Unset |
| `head` | Full SHA of the pinned PR head commit (40 or 64 hex digits) | Unset |
| `github-token` | GitHub token with `pull-requests: write` for posting and editing and `contents: write` for resolving threads | Required |
| `repository` | GitHub repository as `owner/repo` | Current workflow repository |

## Local CLI

Install stable Rust with Cargo, Git 2.45 or later, and the official [OpenCode V2.4.2 release](https://github.com/anomalyco/opencode/releases/tag/v2.4.2). Put that OpenCode binary on `PATH`. Install Sentinel from this repository:

```sh
cargo install --path . --locked
```

Set the same `LLM_API_URL` and `LLM_MODEL_ID` environment variables. `LLM_API_TYPE`, `LLM_REASONING_EFFORT`, and `LLM_AGENT_CONCURRENT` are also optional environment variables. Provide `LLM_API_KEY` in the environment if authentication is required. To set either token limit, use `--llm-max-input-tokens` or `--llm-max-output-tokens`, or set the corresponding `LLM_MAX_INPUT_TOKENS` or `LLM_MAX_OUTPUT_TOKENS` environment variable. Flags take precedence. Run from the repository to review:

```sh
export LLM_API_URL=https://llm.example.com/v1
export LLM_MODEL_ID=team/reviewer
sentinel review --base main --language en --llm-max-input-tokens 1M --llm-max-output-tokens 128K
```

Use `--language en` or `--language ja`, or set `SENTINEL_LANGUAGE`. This sets the language of the generated title, description, and evidence. Suggested code, JSON keys, category and severity labels, and file paths are not translated.

Set the session timeout with `--llm-agent-timeout-seconds` or `LLM_AGENT_TIMEOUT_SECONDS`. The legacy `--timeout-seconds` flag is an alias, and `SENTINEL_TIMEOUT_SECONDS` is used if the new variable is unset or empty.

For native OpenCode settings, use `--model`, optional `--providers`, and `SENTINEL_PROVIDER_API_KEY` if needed. Leave the API-mode flags and variables unset; `LLM_AGENT_CONCURRENT` and `LLM_AGENT_TIMEOUT_SECONDS` can still be set.

Sentinel reviews committed changes from the merge base to the head. JSON goes to stdout; an empty diff skips the initial review and returns `{"findings":[]}`. Checks for fixes to existing threads still run when producing a PR artifact and there is a relevant change since the original comment. Run and validation errors go to stderr and produce a nonzero exit code. Finding severity does not affect the exit code.

### Implementation

1. Resolve both refs to commits and collect a bounded Git patch. Return an empty review without starting OpenCode when there is no diff.
2. Group changed folders by role and split large groups at file boundaries. Give each independent review session its instructions and assigned patch in a temporary workspace with project discovery disabled.
3. The review agent submits its scope's findings through the local OpenCode tool `sentinel_submit_review`, which returns only a receipt. The submission uses typed fields for the label (category and severity), title, description, optional suggestion, and file, line, and evidence metadata. This is the agent's only tool; it has no shell, file, or GitHub tools.
4. Validate and combine the submissions in Rust. The review artifact keeps the existing flat JSON representation of each finding. Report execution or validation failures on stderr with a nonzero exit code.

The model and API must support tool calls. Planning and thread comparison still use assistant text from the [OpenCode CLI](https://opencode.ai/docs/cli/commands/#run). Sentinel rejects event streams that reach 1 MiB and caps the combined review submissions across all scopes at 1 MiB.

The local review validates each finding's shape and checks that its file was assigned to the session. The publish action checks its location against GitHub's PR diff. Cross-group review, repository-wide context, and merge gates are later milestones.

### Trust boundary

Use trusted workflow inputs and a trusted Sentinel checkout. The review sends the Git patch, including deleted lines, to the configured model. The comparison sends fresh findings and the first comments of candidate threads with overlapping line ranges. Resolution checks send candidate threads' first comments and their file diffs from the originally reviewed commits to the current head. Only use a provider authorized to receive that data. Keep credentials out of URLs and `providers`; pass the key separately with `LLM_API_KEY` (or `api-key` / `SENTINEL_PROVIDER_API_KEY` for native settings).

The review engine uses only the selected provider's definition from `providers` (up to 64 KiB), and generates the review agent and permission rules itself. `{env:...}` and `{file:...}` substitutions are not supported. OpenCode reads no personal OpenCode sessions or credentials and receives no GitHub token.

The workspace and tool restrictions are not an OS sandbox or a network filter. This version is not intended to run on untrusted pull requests with privileged credentials. Local Git metadata and configuration, host-managed OpenCode settings, and the explicitly selected provider remain trusted.

Sentinel uses Git's textual diff; it does not request binary patches or expand submodules. Patches that reach 512 KiB or are not valid UTF-8 are rejected rather than silently truncated.

## Development checks

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
