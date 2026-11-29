# Sentinel Review

[日本語](docs/README.ja.md)

**AI writes. Sentinel guards.**

Sentinel Review aims to catch the design and maintenance problems that are easy to miss in a locally correct change: blurred responsibilities, duplicate implementations, and unnecessary complexity. Its goal is to review each feature in an isolated session, then check how the features fit together. Phase 1 starts with the local engine below.

## GitHub Actions

Use the repository's root [review action](action.yml) in a job's `steps`:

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

The actions and the `v1` tag have not been published yet. Use `@v1` after publication, or replace `v1` with a trusted, published commit SHA that contains both actions.

The review step runs OpenCode and outputs `review-file`. It does not post to the PR or create another job. To post the review, upload the file as an artifact and call the [publish action](publish/action.yml) in a separate job.

### PR workflow example

Save this workflow as `.github/workflows/sentinel-review.yml`. It is intended for trusted same-repository PRs on GitHub.com and skips fork PRs. Set `LLM_API_URL` and `LLM_MODEL_ID` as repository variables (`vars`), or write their values directly in `with`. If the API requires authentication, add the `LLM_API_KEY` repository secret. Leave `LLM_API_TYPE`, `LLM_REASONING_EFFORT`, and `LLM_AGENT_CONCURRENT` unset or empty to use the defaults below.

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

The publisher checks that the PR is open and that its base and head commits still match the review. Up to 50 findings on head-side lines in the PR diff become inline comments in **Files changed**. Remaining findings go in the review body. Empty or out-of-date results do not create a review.

Sentinel uses the first comment from resolved inline threads on the same PR as review context, even when the thread was resolved without a code change. When findings and resolved comments refer to the same file, one additional model call compares the code, cause, and conditions. A wording or line-number change does not make a finding new. Sentinel keeps new or uncertain findings, including issues materially changed by the current diff. If the comparison fails, Sentinel warns and keeps the findings.

The review job needs `pull-requests: read`. If history retrieval fails, Sentinel warns and continues. History is limited to 4 KiB per comment and 16 KiB in total, including paths. If candidate findings exceed 64 KiB as JSON, Sentinel skips the comparison and keeps them.

### Reusable workflow

To let Sentinel define both jobs, call the [reusable workflow](.github/workflows/review.yml) from your `pull_request` workflow with `jobs.<id>.uses: seyukun/sentinel-review/.github/workflows/review.yml@<ref>`. Replace `<ref>` with a trusted, published commit SHA or tag that contains the workflow.

Grant the calling job `contents: read` and `pull-requests: write`. Set `LLM_API_URL` and `LLM_MODEL_ID` in `with`. If authentication is required, pass the repository secret as `secrets.LLM_API_KEY` on the calling job. For native OpenCode settings, use `with.model`, `with.providers`, and `secrets.api-key` as applicable. The reusable workflow also runs only for same-repository PRs on GitHub.com and grants write access only to the publish job.

`with.LLM_API_TYPE` and `with.LLM_REASONING_EFFORT` are optional strings. `with.LLM_AGENT_CONCURRENT` is an optional number (positive integer, default `1`); for example, specify `LLM_AGENT_CONCURRENT: 2` without quotes. `with.timeout-seconds` is optional (number, default `120`).

### Review action inputs

In API mode, set `LLM_API_URL` and `LLM_MODEL_ID` together. Sentinel generates the OpenCode JSON configuration automatically. Leave `LLM_API_TYPE`, `LLM_API_URL`, `LLM_MODEL_ID`, `LLM_API_KEY`, and `LLM_REASONING_EFFORT` unset when using native OpenCode inputs (`model`, `providers` including `{}`, or `api-key`). `LLM_AGENT_CONCURRENT` works in both modes.

| Input | Description | Default |
| --- | --- | --- |
| `base` | Base Git ref or commit SHA | Required |
| `head` | Head Git ref or commit SHA | `HEAD` |
| `LLM_API_TYPE` | `completions` (OpenAI Chat Completions), `responses` (OpenAI Responses), or `anthropic` (Anthropic Messages API) | `completions` in API mode |
| `LLM_API_URL` | HTTP(S) base URL (for example, `https://llm.example.com/v1`) or a full endpoint URL ending in `/chat/completions` for `completions`, `/responses` for `responses`, or `/messages` for `anthropic`. No query, fragment, or user info. | Unset |
| `LLM_MODEL_ID` | Model ID sent to the API (for example, `team/reviewer`) | Unset |
| `LLM_API_KEY` | API key from GitHub Secrets, only if authentication is required | Unset |
| `LLM_REASONING_EFFORT` | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`. Supported levels depend on the API and model. `none` and `minimal` are invalid for `anthropic`. Omit this input if the API or model does not support setting reasoning effort. | No override |
| `LLM_AGENT_CONCURRENT` | Maximum number of concurrent review sessions (positive integer) | `1` |
| `model` | Native OpenCode `provider/model`, optionally with `#variant` | Required in native mode |
| `providers` | Native [OpenCode provider definitions](https://opencode.ai/docs/providers/) as a JSON object, including custom endpoints and request settings | `{}` |
| `api-key` | Provider API key from GitHub Secrets | Unset |
| `timeout-seconds` | Timeout per OpenCode review session, in seconds (positive integer) | `120` |
| `format` | Output format | `json` (only supported value) |
| `working-directory` | Path to the repository to review, relative to the workflow workspace | `.` |

With `LLM_AGENT_CONCURRENT=1`, Sentinel reviews the entire diff in one session. With `2` or more, it splits the diff by top-level directory and puts root-level files in one group. Each group gets an independent session, with at most the configured number running at once. If the diff cannot be split, Sentinel uses one session.

Each session gets its own group's diff and the shared resolved-comment history. Use `1` to review changes across directories together. Sentinel combines the results into a single review. If any session fails, the entire review fails.

The review action exposes `review-file` for artifact upload and `review-json` for workflows that use the result directly.

### Publish action inputs

Call `seyukun/sentinel-review/publish@<ref>` in a separate job to publish a review artifact.

| Input | Description | Default |
| --- | --- | --- |
| `pr-number` | GitHub pull request number | Required |
| `review-file` | Absolute path to the downloaded review artifact JSON | Required |
| `github-token` | GitHub token with `pull-requests: write` | Required |
| `repository` | GitHub repository as `owner/repo` | Current workflow repository |

## Local CLI

Install stable Rust with Cargo, Git 2.45 or later, and the official [OpenCode V2.4.2 release](https://github.com/anomalyco/opencode/releases/tag/v2.4.2). Put that OpenCode binary on `PATH`. Install Sentinel from this repository:

```sh
cargo install --path . --locked
```

Set the same `LLM_API_URL` and `LLM_MODEL_ID` environment variables. `LLM_API_TYPE`, `LLM_REASONING_EFFORT`, and `LLM_AGENT_CONCURRENT` are also optional environment variables. Provide `LLM_API_KEY` in the environment if authentication is required. Run from the repository to review:

```sh
export LLM_API_URL=https://llm.example.com/v1
export LLM_MODEL_ID=team/reviewer
sentinel review --base main
```

For native OpenCode settings, use `--model`, optional `--providers`, and `SENTINEL_PROVIDER_API_KEY` if needed. Leave the API-mode variables unset; `LLM_AGENT_CONCURRENT` can still be set.

Sentinel reviews committed changes from the merge base to the head. JSON goes to stdout; an empty diff returns `{"findings":[]}` without starting OpenCode. Run and validation errors go to stderr and produce a nonzero exit code. Finding severity does not affect the exit code. OpenCode event streams that reach 1 MiB are rejected. In parallel mode, combined assistant responses must not exceed 1 MiB.

### Implementation

1. Resolve both refs to commits and collect a bounded Git patch. Return an empty review without starting OpenCode when there is no diff.
2. Send the review instructions and patch on stdin to `opencode run --standalone` for the whole diff or each group. Each session uses a temporary workspace with project discovery and agent tools disabled.
3. Validate and combine the results in Rust. Report execution or validation failures on stderr with a nonzero exit code.

The [OpenCode SDK](https://opencode.ai/docs/build/sdk/) and [HTTP client](https://opencode.ai/docs/build/client/) are TypeScript packages (`@opencode/sdk` and `@opencode/client`). Rust uses the [official CLI](https://opencode.ai/docs/cli/commands/#run) instead of hosting a server and managing its session API. Its JSONL stream describes run events, not the findings schema: Sentinel checks the outcome, extracts the assistant text, and validates it separately. The OpenCode version is pinned to that event contract.

The local review validates the shape of each finding. The publish action checks its location against GitHub's PR diff. Feature detection, per-feature sessions, cross-feature review, repository-aware context, automatic thread resolution, and merge gates are later milestones.

### Trust boundary

Use trusted workflow inputs and a trusted Sentinel checkout. The review sends the Git patch, including deleted lines, and available PR review context to the configured model. Only use a provider authorized to receive that data. Keep credentials out of URLs and `providers`; pass the key separately with `LLM_API_KEY` (or `api-key` / `SENTINEL_PROVIDER_API_KEY` for native settings).

The review engine uses only the selected provider's definition from `providers` (up to 64 KiB), and generates the review agent and permission rules itself. `{env:...}` and `{file:...}` substitutions are not supported. OpenCode reads no personal OpenCode sessions or credentials and receives no GitHub token.

The workspace and tool restrictions are not an OS sandbox or a network filter. This version is not intended to run on untrusted pull requests with privileged credentials. Local Git metadata and configuration, host-managed OpenCode settings, and the explicitly selected provider remain trusted.

Sentinel uses Git's textual diff; it does not request binary patches or expand submodules. Patches that reach 128 KiB or are not valid UTF-8 are rejected rather than silently truncated.

## Development checks

```sh
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```
