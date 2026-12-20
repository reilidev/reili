<div align="center">
  <h1>Reili</h1>
  <img src="./docs/assets/reili.png" alt="Reili logo" width="240" />
  <p><strong>An AI teammate for SRE and DevOps, focused on read-only analysis and reporting</strong></p>
  <p>
    Investigate alerts quickly from Slack with Datadog telemetry and GitHub context.
  </p>
</div>

## What is Reili?
Reili works as an AI teammate on your team, handling SRE and DevOps responsibilities.

When you assign a task to Reili, it will gather information from sources such as Datadog, GitHub, JIRA, Slack, and configured knowledge bases to carry out the work
As a general rule, Reili does not make changes to the production environment or perform recovery operations; instead,
it uses the gathered information to investigate issues and generate reports.

<img src="./docs/assets/usecase.png" alt="Usecase" />

## Why Reili

SRE, DevOps, and on-call engineers spend much of their time on alert response — checking dashboards, reading diffs, and deciding whether
action is needed. Reili takes that work off your plate.

- Let you decide exactly what permissions each connector can request and what authority you delegate to Reili, instead of accepting a fixed permission set chosen by a hosted app provider
- Work in Slack public channels like a teammate, from the ongoing conversation where your team is already collaborating
- Connect Datadog telemetry, GitHub repositories and changes, optional JIRA ticket search, optional knowledge base docs, and relevant Slack public-channel history to build the context it needs
- Expand over time to cover additional external services beyond Datadog, GitHub, JIRA, and Slack

Core:

- **Objective-driven**: give Reili long-term objectives in `reili.toml` (for example "keep checkout
  reliable"); it works toward them on a schedule on the team's issues, like a teammate, and reports to Slack
- **Read-focused**: Reili reads and reports — it never changes your infrastructure
- **Cross-service**: works across Datadog, GitHub, JIRA, Slack, and optional knowledge base search today, with additional services planned over time
- **Chat-based**: currently works in Slack

## Architecture

Reili ships as a single Rust binary that connects to Slack (Socket Mode or HTTP) and runs
assigned tasks as queued jobs executed by an AI lead agent.

### Connectors

Reili talks to Slack as its channel — mentions arrive as Slack Events, replies and progress go
back out, and Canvas holds optional memory — and reads through a Connectors layer of
allowlisted, read-only tool sources: Datadog, GitHub, JIRA, and esa today, with more added over
time.

```mermaid
flowchart TD
    Reili(("Reili"))

    subgraph Slack
        Events["Events<br/>(messages)"]
        Canvas["Canvas<br/>(memory)"]
    end

    subgraph Connectors
        Datadog["Datadog"]
        GitHub["GitHub"]
        JIRA["JIRA"]
        Esa["esa"]
        More(("…"))
    end

    Reili <--> Events
    Reili <--> Canvas
    Reili <--> Datadog
    Reili <--> GitHub
    Reili <--> JIRA
    Reili <--> Esa
    Reili -.-> More

    style More stroke-dasharray: 5 5
```

Objective cycles run in the same binary: a scheduler runs each objective at its scheduled times with
the same agent stack, working on the team's GitHub issues (see [Autonomous Objectives](#autonomous-objectives)).

A Slack mention is parsed, authorized, and enqueued as a task job into an in-memory queue
(jobs are not durable across restarts). Worker tasks in the same process claim jobs and run
them: each job loads the Slack thread context plus the channel's recent reusable Reili memories
(when a Slack Canvas memory backend is configured), then hands the
task to a lead agent. The lead agent delegates work through a single `spawn_agent` tool —
for each delegation it writes the sub-agent's mission and picks a minimal tool set from a
compact catalog of read-only connector tools. Guardrails such as the GitHub org scope are
enforced in code, not left to the model.

```mermaid
sequenceDiagram
    autonumber
    participant User as Slack user
    participant Ingress as Ingress<br/>(router · gates)
    participant Queue as Job queue
    participant Worker as Task worker
    participant Lead as Lead agent
    participant Sub as Sub-agents<br/>(spawned per delegation)
    participant Ext as Datadog · GitHub ·<br/>JIRA · esa · Web

    User->>Ingress: "@Reili" mention<br/>(Socket Mode or HTTP)
    Ingress->>User: 👀 reaction + control message<br/>with Cancel button
    Ingress->>Queue: enqueue task job
    Worker->>Queue: claim job
    Worker->>Lead: run task with thread history<br/>+ memory context
    loop until the task is complete
        Lead->>Sub: spawn_agent<br/>(mission + minimal tool set)
        Sub->>Ext: read-only MCP / API calls
        Sub-->>Lead: evidence-based findings
        Lead-->>User: progress updates in thread
    end
    Lead-->>Worker: final report
    Worker->>User: evidence-backed reply in thread
```


## Quick Start

### 1. Prerequisites

- Slack App
  - Create and install it from [slack-app-manifest.yml](./slack-app-manifest.yml) or 
  <a href="https://api.slack.com/apps?new_app=1&amp;manifest_yaml=display_information%3A%0D%0A++name%3A+Reili%0D%0Afeatures%3A%0D%0A++bot_user%3A%0D%0A++++display_name%3A+Reili%0D%0A++++always_online%3A+true%0D%0Aoauth_config%3A%0D%0A++scopes%3A%0D%0A++++bot%3A%0D%0A++++++-+reactions%3Awrite%0D%0A++++++-+app_mentions%3Aread%0D%0A++++++-+canvases%3Aread%0D%0A++++++-+canvases%3Awrite%0D%0A++++++-+channels%3Ahistory%0D%0A++++++-+channels%3Aread%0D%0A++++++-+chat%3Awrite%0D%0A++++++-+files%3Aread%0D%0A++++++-+usergroups%3Aread%0D%0A++++++-+assistant%3Awrite%0D%0A++++++-+search%3Aread.files%0D%0A++++++-+search%3Aread.public%0D%0A++++++-+search%3Aread.users%0D%0A++pkce_enabled%3A+false%0D%0Asettings%3A%0D%0A++event_subscriptions%3A%0D%0A++++request_url%3A+https%3A%2F%2Fexample.com%2Fslack%2Fevents%0D%0A++++bot_events%3A%0D%0A++++++-+app_mention%0D%0A++++++-+file_shared%0D%0A++++++-+message.channels%0D%0A++interactivity%3A%0D%0A++++is_enabled%3A+true%0D%0A++org_deploy_enabled%3A+false%0D%0A++socket_mode_enabled%3A+true%0D%0A++token_rotation_enabled%3A+false%0D%0A" target="_blank">Create App from manifest link</a>
  - In Slack App settings, open `Agents & AI Apps` and turn on `Agent or Assistant` so Bot Token based Slack search is available
  - Configure the required scopes, events, and Interactivity using
    [Slack Permissions and API Usage](./docs/capabilities-and-permissions.md#slack-permissions-and-api-usage).
- Datadog API Key + APP Key for the Datadog MCP server, or, when Reili runs on AWS, a Datadog
  Workload Identity Federation identity mapping for its IAM role instead of the keys
- OpenAI API Key, Anthropic API Key, AWS credentials with permission to use Amazon Bedrock (or a
  Bedrock API key / IAM role for Bedrock Mantle), or Google Cloud ADC with permission to call
  Vertex AI Gemini models
- GitHub App credentials for the repositories Reili works with
  - Create and install it from <a href="https://reilidev.github.io/reili/create-github-app" target="_blank">Create GitHub App</a>
  - Configure the required permissions and scope in
    [GitHub Permissions and Scope](./docs/capabilities-and-permissions.md#github-permissions-and-scope).
- Optional esa access token with `read` scope when you want Reili to search and read esa posts.
- Optional JIRA integration via the Atlassian Rovo MCP server, when you want Reili to search and
  reference JIRA tickets:
  - An Atlassian org admin must enable "Authentication via API token" for the Rovo MCP server
    (Atlassian Administration → Rovo → Rovo MCP server → Authentication) and issue a service
    account API token.
  - Configure the required scope in
    [JIRA Permissions and Scope](./docs/capabilities-and-permissions.md#jira-permissions-and-scope).
  - A Jira project admin must also grant the service account `Browse Projects` in each project's
    permission scheme; the API token scope alone doesn't grant issue visibility.

### 2. Configure `reili.toml`

Use [`config/default.toml`](./config/default.toml) as the checked-in template for runtime settings:

```bash
cp config/default.toml reili.toml
```

For a stripped-down example that relies on defaults, see [`config/minimum.toml`](./config/minimum.toml).

Then edit `reili.toml` for your environment.

Non-secret settings live in `reili.toml`, including:

- server port
- conversation language
- Slack connection mode
- Slack channel table (`[[channel.slack.channels]]`) opting channels in to mention responses
  and LLM-judged auto-responses, plus optional Slack actor authorization
- selected AI backend and backend-specific non-secret settings, including optional separate
  backends for the lead agent, sub-agents, and the `search_web` tool
- Datadog connections (`[connector.datadog.connection.<name>]`): site and API/application key env vars,
  or a `workload_identity_federation` table for keyless AWS-based authentication
- GitHub MCP URL and search scope org, plus one or more named GitHub connections
  (`[connector.github.connection.<name>]`: App ID, installation ID, and private-key env var)
- optional esa connections (`[connector.esa.connection.<name>]`): team name and access-token env var
- optional JIRA connections (`[connector.jira.connection.<name>]`): site and service-account-API-token env var
- optional Slack Canvas memory (`[memory.slack]`): `canvas_id` and an optional per-channel `cap`
- optional OpenTelemetry trace export (`[tracing.otlp]`): OTLP/gRPC `endpoint` and an optional
  `service_name`

Runtime config resolution is:

1. `--config /path/to/reili.toml`
2. `./reili.toml`

If neither path exists, startup fails.

### 3. Configure Secrets

Use [`.env.example`](./.env.example) as a starting point and copy it to `.env`:

```bash
cp .env.example .env
```

Then fill in the secret values referenced by `reili.toml`.

Required secrets depend on your selected Slack mode and backend:

- `SLACK_BOT_TOKEN`
- `SLACK_APP_TOKEN` when `channel.slack.socket_mode = true`
- `SLACK_SIGNING_SECRET` when `channel.slack.socket_mode = false`
- `DATADOG_API_KEY` and `DATADOG_APP_KEY`, unless the Datadog connection uses Workload Identity
  Federation
- `GITHUB_APP_PRIVATE_KEY`
- `ESA_ACCESS_TOKEN` when a `[connector.esa.connection.<name>]` is configured
- `JIRA_SERVICE_ACCOUNT_API_TOKEN` when a `[connector.jira.connection.<name>]` is configured
  (or the env var you name in that connection)
- `LLM_OPENAI_API_KEY` when the selected backend uses `provider = "openai"`
- `LLM_ANTHROPIC_API_KEY` when the selected backend uses `provider = "anthropic"`
- The env var named by `api_key_env` (e.g. `LLM_BEDROCK_MANTLE_API_KEY`) when the selected backend
  uses `provider = "bedrock_mantle"` with `api_key_env` set; not needed for its IAM-role auth mode

The GitHub integration talks to a streamable HTTP MCP server and exposes a small allowlisted set
of raw GitHub MCP read tools to the GitHub agent. File reads are exposed through a
`read_file` wrapper that returns a bounded, line-numbered window (`offset`/`limit`) over the
server-side `get_file_contents` tool, so large files are read incrementally instead of loading the
whole file into context.
Datadog needs no connection table: without one, the defaults apply (`datadoghq.com`, `DATADOG_API_KEY`,
`DATADOG_APP_KEY`). To change them, define `[connector.datadog.connection.<name>]`; with several
connections, name the one the Datadog connector uses with `mcp_connection` in `[connector.datadog]`.
On AWS, Datadog can use Workload Identity Federation instead of keys: add
`[connector.datadog.connection.<name>.workload_identity_federation]` with `org_uuid` and leave
`api_key_env`/`app_key_env` unset. AWS credentials come from the AWS SDK chain (optional
`aws_profile`, `aws_region`, `aws_assume_role_arn`); Datadog setup is in
[Datadog Permissions and API Usage](./docs/capabilities-and-permissions.md#datadog-permissions-and-api-usage).

Example with EKS IRSA:

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: reili
  annotations:
    eks.amazonaws.com/role-arn: arn:aws:iam::111111111111:role/reili
---
# Reili Pod spec
serviceAccountName: reili
containers:
  - name: reili
    env:
      - name: AWS_ROLE_SESSION_NAME  # fixes the ARN Datadog sees
        value: reili
```

```toml
[connector.datadog.connection.default.workload_identity_federation]
org_uuid = "00000000-0000-0000-0000-000000000000"
```

Map `arn:aws:sts::111111111111:assumed-role/reili/reili` to a read-only Datadog service account. Do
not set `AWS_ACCESS_KEY_ID` in the Pod; it takes precedence over IRSA.

GitHub connections are named tables, `[connector.github.connection.<name>]`, each holding one GitHub
App installation, so other settings can pick one by name: `mcp_connection` in `[connector.github]`
for the MCP connector and `connection` in `[work_state.github]` for Work State. Either may be
omitted while only one connection is defined.
Scope org and MCP URL are configured in `reili.toml` too.

The Datadog integration talks to the Datadog-hosted MCP server and internally requests the
`core,security,dashboards,synthetics` toolsets. Reili still exposes only an allowlisted read-only
subset of those tools, including dashboard detail retrieval and Synthetic test reads when Datadog
returns them for your plan and application key permissions. To change the subset, set `tools` and
`disallowed_tools` in `[connector.datadog]`; see
[Datadog tool selection](./docs/capabilities-and-permissions.md#datadog-permissions-and-api-usage).

The optional esa integration is enabled only when a `[connector.esa.connection.<name>]` is defined in
`reili.toml`; omit the connection tables to disable both. With several connections, name the one the esa
sub-agent uses with `agent_connection` in `[connector.esa]`.

The optional JIRA integration is enabled only when a `[connector.jira.connection.<name>]` is defined
in `reili.toml`. While a single connection is defined it is used as is; with several, name the one
the investigation sub-agent uses with `mcp_connection` in `[connector.jira]`. When configured, it talks to the Atlassian Rovo MCP server (`https://mcp.atlassian.com/v1/mcp`)
using a service account API token, and exposes a small allowlisted set of read-only Jira MCP tools —
JQL search, issue detail, remote issue links, and available workflow transitions — to spawned
sub-agents. Which JIRA projects Reili can read is governed by the service account token's own
permissions on the Atlassian side, not by Reili configuration. The configured `site` is stamped
onto every call as the Atlassian `cloudId`, so a sub-agent can never target a different Atlassian
site. Omit the connection tables to disable it.

The optional memory feature is enabled only when `[memory.slack]` is present in `reili.toml`. Reili
stores reusable, durable investigation facts in a single shared Slack Canvas that you create
manually and reference by `canvas_id`. Each channel occupies its own section (keyed by channel ID),
plus one shared section for facts that apply across every channel; each memory is a
Fact/Evidence/Scope note linking back to the originating thread. When a task runs, the lead agent
recalls that channel's memories plus the shared memories as investigation hints, and persists new
durable facts through two lead-only tools: `save_memory` (scoped to the current channel) and
`save_shared_memory` (applies across all channels — for organization-wide conventions, shared
tooling, or cross-team policies). Set `cap` to bound how many memories are retained per section
(default 15); older entries are pruned as new ones are saved. Omit `[memory.slack]` to disable
memory entirely: no context is recalled and neither tool is registered.

**Slack Canvas requires a paid Slack plan**, and the bot needs the `canvases:read` and
`canvases:write` scopes (plus the existing `files:read`). After creating the canvas, open its
**share settings** and:

- grant **Reili (the bot) both read and write (can edit)** access — canvases default to "only
  invited people can access", so without this `files.info` returns `not_visible` and memory is
  silently skipped;
- grant access to the **team members who need it**, so people can read and curate the stored
  memories directly in Slack.

(Equivalently, share the canvas to a channel the bot is a member of with edit access, or call
`canvases.access.set`.)

The optional OpenTelemetry trace export is enabled only when `[tracing.otlp]` is present in
`reili.toml`. When configured, Reili exports agent- and LLM-call-level spans (per-agent-turn spans,
per-completion-call spans with token usage, model, and response metadata) over OTLP/gRPC to the
configured `endpoint`. 

`SLACK_APP_TOKEN` must be a Slack App-Level Token that starts with `xapp-`.

Reili runs a lead agent (the task runner) that delegates work to sub-agents spawned on the fly
through a single `spawn_agent` tool. For each delegation, the lead writes the sub-agent's
instructions and picks a minimal tool set from a compact catalog, mixing tools from different
sources (Datadog, GitHub, esa, JIRA) when needed. Guardrails like the GitHub org scope are enforced
in code, not left to the lead.

By default the lead and spawned sub-agents both use `default_backend`. To run sub-agents on a
different model than the lead, point `ai.lead_backend` and `ai.sub_agent_backend` at named backends
in `[ai.backends]`. The two backends must use the same provider. A common setup is a stronger model
for the lead and a cheaper, faster model for sub-agents. Either key falls back to `default_backend`
when omitted. For `provider = "bedrock"` backends, `aws_profile`/`aws_region`/`aws_assume_role_arn`
are honored per role: sub-agent calls use the `sub_agent_backend`'s own AWS settings rather than
inheriting the lead's, so lead and sub-agent models can live in different AWS regions — or, with
`aws_assume_role_arn`, in different AWS accounts.

The `search_web` tool's provider is configured independently through `ai.web_search_backend`,
which falls back to the lead backend when omitted. It must resolve to an `openai` or `anthropic`
backend — those are the only providers with a supported web search integration; Reili refuses to
start otherwise. This matters because Bedrock, Bedrock Mantle, and Vertex AI backends cannot be
used for web search (see below); set `ai.web_search_backend` to an `openai` or `anthropic` backend
to give a Bedrock-, Bedrock-Mantle-, or Vertex-AI-backed Reili working web search. The one
exception is an openai/xai-family `bedrock_mantle` lead backend with `ai.web_search_backend` left
unset: Reili starts without a `search_web` backend, since that lead already searches the web
natively (see below).

When the selected backend uses `provider = "anthropic"`, Claude is called through the Anthropic
API.

- Set `api_key_env = "LLM_ANTHROPIC_API_KEY"` on that backend in `reili.toml`.
- Supported Anthropic model values are `claude-opus-4-6`, `claude-sonnet-4-6`, and
  `claude-haiku-4-5`.
- `search_web` uses Anthropic's web search server tool. Your Anthropic organization administrator
  must enable web search in Claude Console, or the tool will return a soft error payload instead of
  live search results.

When the selected backend uses `provider = "bedrock"`, AWS credentials are loaded from the standard
AWS SDK chain. Set `aws_profile` and `aws_region` in `reili.toml` when you want to force a named
profile or region for that backend. The underlying AWS credentials still come from the normal AWS
environment or profile chain.

- Set `aws_assume_role_arn` to switch into a role before calling Bedrock. The credentials from
  `aws_profile` (or the default chain) are the base identity for the STS `AssumeRole` call.
- Bedrock has no supported web search integration. If `ai.web_search_backend` is left unset and the
  lead backend uses `provider = "bedrock"`, Reili fails to start; point `ai.web_search_backend` at
  an `openai` or `anthropic` backend to enable `search_web`.

When the selected backend uses `provider = "bedrock_mantle"`, models are called through
[Amazon Bedrock powered by AWS Mantle](https://docs.aws.amazon.com/bedrock/latest/userguide/bedrock-mantle.html)
— a separate service from `bedrock` above, with its own IAM action namespace
(`bedrock-mantle:*`). Bedrock Mantle hosts different model providers on different paths and wire
protocols; Reili detects which one to use from the `model_id` prefix:

- `openai.*` and `xai.*` (Grok) — the OpenAI Responses API, at
  `https://bedrock-mantle.<region>.api.aws/openai/v1`.
- `anthropic.*` — the native Anthropic Messages API, at
  `https://bedrock-mantle.<region>.api.aws/anthropic/v1`.

`model_id` is the plain Bedrock Mantle model ID with no `us.`/`global.` region prefix (e.g.
`openai.gpt-5.6-sol`, not the `us.openai.gpt-5.6-sol` cross-Region profile ID used on
`bedrock-runtime`). The lead and sub-agent models must belong to the same family; mixing e.g. an
`openai.*` lead with an `anthropic.*` sub-agent fails at startup. Set `model_id` and `aws_region`
in `reili.toml`; `aws_region` is required since it picks the endpoint. Authenticate with either a
bearer API key or an IAM role — the two are mutually exclusive, and setting both fails at startup:

- **API key**: set `api_key_env` to the name of an env var holding a **long-term** Bedrock API key
  (`aws iam create-service-specific-credential --service-name bedrock.amazonaws.com`). Short-term
  keys expire within 12 hours and require an external token generator to refresh, so they aren't a
  fit for Reili's long-running process.
- **IAM role**: leave `api_key_env` unset and Reili SigV4-signs each request with AWS credentials
  from the standard AWS SDK chain, honoring `aws_profile` and `aws_assume_role_arn` exactly like the
  `bedrock` backend above. Sub-agent calls use the `sub_agent_backend`'s own `aws_region`/auth rather
  than inheriting the lead's, the same way `provider = "bedrock"` honors per-role AWS settings.
- IAM policies need `bedrock-mantle:CreateInference` scoped to the account's Bedrock Mantle project
  resource for IAM-role auth, or `bedrock-mantle:CallWithBearerToken` on `Resource: "*"` for API-key
  auth — see
  [Actions, resources, and condition keys for Amazon Bedrock Powered by AWS Mantle](https://docs.aws.amazon.com/service-authorization/latest/reference/list_bedrock-mantle.html).
- `openai.*`/`xai.*` backends get Bedrock Mantle's server-side `web_search` tool automatically
  (see above for what that means for `ai.web_search_backend`). `anthropic.*` backends get no native
  tool, and Bedrock Mantle still has no supported `search_web` integration for them; point
  `ai.web_search_backend` at an `openai` or `anthropic` backend as usual.

When the selected backend uses `provider = "vertexai"`, Google credentials are loaded from
Application Default Credentials.

- Set `project_id`, `location`, and `model_id` in `reili.toml`.
- For Gemini on Vertex AI, `location = "global"` is usually the best default.
- Vertex AI has no supported web search integration either; point `ai.web_search_backend` at an
  `openai` or `anthropic` backend to enable `search_web`.
- If Vertex AI returns `RESOURCE_EXHAUSTED`, verify your project quotas in Google Cloud Quotas (
  `https://console.cloud.google.com/iam-admin/quotas`) and adjust them if needed.

### 4. Run Reili

To run Reili locally with Docker, provide both `.env` and `reili.toml`:

```bash
docker run --rm \
  --env-file .env \
  -v "$(pwd)/reili.toml:/home/reili/reili.toml:ro" \
  ghcr.io/reilidev/reili:latest
```

If you are using HTTP mode, publish the application port as well:

```bash
docker run --rm \
  --env-file .env \
  -v "$(pwd)/reili.toml:/home/reili/reili.toml:ro" \
  -p 3000:3000 \
  ghcr.io/reilidev/reili:latest
```

If you need to override discovery order explicitly, pass `--config` to the runtime:

```bash
docker run --rm \
  --env-file .env \
  -v "$(pwd)/reili.toml:/work/reili.toml:ro" \
  ghcr.io/reilidev/reili:latest \
  --config /work/reili.toml
```

For HTTP mode, Slack must be able to reach both `/slack/events` and `/slack/interactions`. In
local development, use a public tunnel such as `ngrok` or `Cloudflare Tunnel` and set both the
Slack Event Subscriptions Request URL and the Interactivity Request URL to that public HTTPS URL.

## Usage

Mention the bot in Slack with a task request:

```text
@Reili Please investigate this alert.
```

What happens:

1. It posts a task control message with a `Cancel` button in the thread
2. It posts task progress in the thread
3. It loads current thread context and, when memory is configured, the channel's recent reusable
   Reili memories from the shared Slack Canvas
4. It works across Datadog, GitHub, optional JIRA, and configured knowledge sources
5. It replies with an evidence-backed summary

If you need to stop a queued or running task, click `Cancel` on that task's control
message in the same Slack thread.

## Autonomous Objectives

Besides answering mentions, Reili can pursue long-term objectives defined in `reili.toml`:

```toml
[work_state.github]                 # Work State backend (GitHub Issues is supported today)
repository = "acme/platform"        # the repository the team tracks its work in

[[objectives]]
id = "checkout-reliability"
description = "Continuously improve checkout-api reliability in production."
schedule = "0 */6 * * *"
timezone = "Asia/Tokyo"
report_channel = "C0123456789"
enabled = true
```

Reili works on the team's issues like a teammate. The team hands it work by adding the
`reili:assignee` label and takes it back by removing it. Items for an objective carry the
`reili-objective:<id>` label; an assigned item without one goes to the default objective (the only
enabled one, or the one with `default = true`), which adds its label. Each cycle moves one item
forward from where the last cycle left it. It reads the discussion on its items and picks one: an
item the team replied on first, then an item whose recorded next step it can take, and only when
none of its items can move, one new piece of work. It does that read-only work (investigating,
reviewing changes, following up) with dynamically composed sub-agents, writes progress as a comment
that ends with the next step, opens a new item for new work, adds `reili:needs-decision` when it
needs the team (including when only the team's fix of its recommendations remains), posts its own
message to Slack when the team should know something, and saves reusable facts to the Canvas memory.
There is no state of its own: the issues, with the next step in Reili's latest comment, are the record.
Replies from repository owners, members, and collaborators steer the next scheduled cycle. Reili
highlights the latest team reply separately from progress history, carries decisions forward, and
removes `reili:needs-decision` when it resumes work; the team does not need to remove it manually.
Work State authenticates with one of the named `[connector.github.connection.<name>]` connections.
While only one is defined, it is used as is: install its App on that repository with Issues read &
write. To keep the read-only MCP App apart from the one that writes issues, define a second
connection and select each by name with `mcp_connection` in `[connector.github]` and `connection`
in `[work_state.github]`.
Work State sits behind a backend-neutral port, so other trackers (for example JIRA) can be added
as backends without changing the objective cycle.
See [`config/default.toml`](./config/default.toml) for every objective setting.

## Permissions and Tool Transparency

Reili is intentionally scoped around task execution and decision support. The current runtime is
read-focused. It can post progress and final replies in Slack, but it does not get shell
access, cluster access, or deployment credentials in production.

At a high level, the current runtime:

- reads from Datadog, GitHub, optional esa posts, optional JIRA tickets, Slack thread history,
  Slack public-channel search, and web lookup integrations, and writes only Slack progress and
  result messages plus, when memory is configured, reusable notes in the shared memory Canvas
- when objectives are configured, additionally writes issues, comments, and labels in exactly one
  configured repository, using a GitHub App token down-scoped to that repository with
  `issues: write` and `metadata: read`, and posts objective reports to each objective's report channel
- exposes only read-only Datadog MCP tools, including dashboard detail retrieval and Synthetic
  test reads when Datadog returns them
- exposes only read-only JIRA MCP tools; which projects are reachable is governed by the service
  account token's Atlassian permissions
- does not register tools for Datadog mutations, GitHub writes, esa writes, JIRA writes,
  remediation, or deployments (Work State writes are application code, never agent tools)
- is designed to analyze and report, not to change infrastructure, Datadog state, or repository
  state

For the full tool inventory, required Slack scopes, Datadog RBAC permissions, GitHub backend
permissions, and LLM data exposure, see
[docs/capabilities-and-permissions.md](./docs/capabilities-and-permissions.md).

## Development

For local development setup, architecture rules, and contributor workflows, see [DEVELOPERS.md](./DEVELOPERS.md).

## Release

Releases are managed with `tagpr` using Git tags and changelog updates; Cargo manifest versions are
not part of the release flow.

## Non-Goals

- Executing operational actions like auto-remediation or auto-deploy
- Running its own database or durable job queue (Work State lives in the configured tracker, today GitHub Issues; knowledge in
  the Slack Canvas, objectives in `reili.toml`)

This project is intentionally focused on read-only task execution and decision support.
