# llm-usage

Standalone terminal dashboard for subscription quota windows. Supports Codex, Claude Code, and Gemini (through CLIProxyAPI) without importing Pi.

```sh
cargo run -- watch                 # refresh every 30 seconds
cargo run -- once                  # one terminal snapshot
cargo run -- json                  # one stable JSON snapshot
cargo run -- json --interval 60 --output ~/.cache/llm-usage/usage.json
cargo run -- once --provider codex
cargo run -- watch --interval 60 --no-color
```

`watch` is the default command. Press `q` to exit. Use `--provider codex`, `--provider claude-code`, or `--provider gemini` repeatedly to filter providers. Gemini is not in the default set; request it explicitly.

### Status bars and widgets

Widgets that poll on a timer should read a file kept fresh by one long-running process rather than spawn `json` on every refresh:

```sh
llm-usage json --source cliproxy --interval 60 --output ~/.cache/llm-usage/usage.json
```

`--output` atomically replaces the file (temporary file plus rename), so readers never see a partial write. Its contents match what `json` prints. `--interval` requires `--output` and keeps the process running until it is terminated, so run it under a service manager such as launchd or systemd. Because one process serves every refresh, in-memory Claude throttling, `Retry-After` cooldowns, discovery caching, and bounded stale fallback all apply between refreshes. Provider failures appear in the JSON as usual; a failed file write is reported on stderr and retried on the next refresh. `--output` without `--interval` writes one snapshot and exits.

## CLIProxyAPI proof of concept

### Quick start with Doppler

From the PoC worktree, in fish or any other shell:

```sh
mise run proxy        # one live snapshot: Codex and Claude Code
mise run proxy watch  # continuous dashboard
mise run proxy json   # JSON output
```

This task injects only `WORK_LLM_USAGE_CLIPROXY_URL` and
`WORK_LLM_USAGE_CLIPROXY_MANAGEMENT_KEY` from Doppler project `shared`, config
`dev_personal`. It disables Doppler's disk fallback cache and keeps your existing
`PI_CODING_AGENT_DIR` and `CLAUDE_CONFIG_DIR`. A pre-existing Doppler CLI login is
required. All proxy settings accept their `WORK_`-prefixed equivalent; a nonempty
unprefixed setting takes precedence.

### Manual configuration

Use `--source cliproxy` on `watch`, `once`, or `json` to fetch **subscription
quota windows** using credentials held by a remote CLIProxyAPI server. Local
credentials are the default (`--source local`); setting proxy environment
variables alone does not change the source.

This PoC targets the **v8 management API**, as served by CLIProxyAPI 8.0.23.
It does not use the older `/v0/management` API.

```sh
export LLM_USAGE_CLIPROXY_URL='http://100.97.112.40:8318'
# Supply this through your work secret manager or a hidden shell prompt.
# In Bash, this avoids putting the secret into shell history:
read -rsp 'CLIProxyAPI management key: ' LLM_USAGE_CLIPROXY_MANAGEMENT_KEY
printf '\n'
export LLM_USAGE_CLIPROXY_MANAGEMENT_KEY

cargo run -- json --source cliproxy --provider codex
cargo run -- once --source cliproxy --provider claude-code
cargo run -- watch --source cliproxy  # Codex and Claude Code

# Remove the key from this shell when finished:
unset LLM_USAGE_CLIPROXY_MANAGEMENT_KEY
```

Run these commands from the PoC checkout, not a checkout without this feature.
When using mise-managed tools noninteractively, prefix commands with `mise exec --`.
`LLM_USAGE_CLIPROXY_URL` accepts an HTTP(S) server base URL or a URL ending in
`/v8/management`; do not supply the `management.html#/auth-files` page URL.

### Remote credentials and account selection

The management key is the **management UI login key**, not a normal inference
API key. It grants administrative access, so use a trusted server and HTTPS or
an encrypted private network. The program never logs the key, does not accept
it as a command-line argument, and refuses management HTTP redirects.

The client lists remote credential metadata using
`GET /v8/management/credentials`, then submits an upstream quota `GET` through
`POST /v8/management/requests/api-call`. Its upstream Authorization header is
literally `Bearer $TOKEN$`; CLIProxyAPI substitutes the selected credential
server-side. The PoC does not download auth files, request credential refreshes,
or write provider tokens anywhere. Provider refresh is left to the proxy.

A single enabled matching credential is selected automatically. If multiple
accounts match, the provider stays unavailable until you select one explicitly.
To fetch quotas for a specific account (for example personal or work) without
changing any login, pass its `auth_index`:

```sh
llm-usage json --source cliproxy \
  --codex-auth-index '<Codex auth_index>' \
  --claude-auth-index '<Claude auth_index>' \
  --interval 60 --output ~/.cache/llm-usage/work.json
```

`--gemini-auth-index` selects an Antigravity credential the same way. The flags work with
`watch`, `once`, and `json` (including `--interval`), so run one process per
account to collect each one independently. They require `--source cliproxy`.
Each flag overrides its environment variable (`LLM_USAGE_CLIPROXY_CODEX_AUTH_INDEX`,
`LLM_USAGE_CLIPROXY_CLAUDE_AUTH_INDEX`, `LLM_USAGE_CLIPROXY_GEMINI_AUTH_INDEX`,
or their `WORK_` variants). A selected index that is missing, disabled, or for a
different provider leaves that provider unavailable; another account is never
used instead. Without the flags or variables, selection is unchanged.

Accounts on another CLIProxyAPI server (for example a personal proxy) are
selected the same way. Pass the server URL and the **name** of the environment
variable that holds its management key; the key itself is never accepted as an
argument:

```sh
read -rsp 'Personal proxy management key: ' PERSONAL_CLIPROXY_KEY; printf '\n'
export PERSONAL_CLIPROXY_KEY
llm-usage json --source cliproxy \
  --cliproxy-url 'https://personal-proxy.example:8318' \
  --cliproxy-key-env PERSONAL_CLIPROXY_KEY \
  --claude-auth-index '<Claude auth_index>' \
  --interval 60 --output ~/.cache/llm-usage/personal.json
```

`--cliproxy-url` and `--cliproxy-key-env` must be used together, so a key for one
server is never sent to another. They override `LLM_USAGE_CLIPROXY_URL` and
`LLM_USAGE_CLIPROXY_MANAGEMENT_KEY` (and their `WORK_` variants), which are not
used as a fallback. An unset or empty named variable leaves every provider
unavailable.

To find the indexes, list the server's credential metadata. This prints only the
provider type, account email, index, and state, never tokens:

```sh
curl -sS -H "Authorization: Bearer $LLM_USAGE_CLIPROXY_MANAGEMENT_KEY" \
  "$LLM_USAGE_CLIPROXY_URL/v8/management/credentials" |
  jq -c '.files[] | {type, email: (.email // .metadata.email), auth_index, disabled, status}'
```

Use the `auth_index` from remote metadata, not the filename or API key. Listed
disabled accounts and accounts of a different provider are never selected.
For Codex, account IDs are taken from credential metadata/attributes or a JSON
`id_token`. If the server only provides a JWT string, or you need a specific
account ID, supply it explicitly:

```sh
export LLM_USAGE_CLIPROXY_CODEX_ACCOUNT_ID='<ChatGPT account ID>'
```

### Gemini through CLIProxyAPI

Gemini quota is read from the proxy's **Antigravity** OAuth credential
(`type: antigravity`); it is available only with `--source cliproxy`:

```sh
llm-usage json --source cliproxy --provider gemini
```

The client needs the credential's `project_id` (from credential metadata or
attributes; `gemini_virtual_project` is also accepted). It never downloads the
auth file. It submits `POST .../v1internal:retrieveUserQuotaSummary` with body
`{"project": "<project_id>"}` through `POST /v8/management/requests/api-call`,
with `Bearer $TOKEN$`; CLIProxyAPI substitutes and refreshes the token. Like the
management UI, it tries the daily, daily-sandbox, and production Cloud Code
hosts in order until one reports Gemini buckets.

Only buckets whose id starts with `gemini-` count; Antigravity's Claude/GPT
pools are ignored. Bucket windows `5h` and `weekly` become the `5h` and `7d`
windows, each reporting its most-used bucket. Select one of several Antigravity
accounts with `--gemini-auth-index` or `LLM_USAGE_CLIPROXY_GEMINI_AUTH_INDEX`.

### Behavior and limitations

- **No local fallback:** proxy mode never calls local provider credential
  discovery, even if remote configuration, authentication, or quota checks fail.
  It neither reads `$PI_CODING_AGENT_DIR/auth.json` nor Claude's local credentials
  or local quota cache. Keep both work-profile variables (`PI_CODING_AGENT_DIR`
  and `CLAUDE_CONFIG_DIR`) set when working in this repository.
- Codex and Claude use the same upstream quota endpoints and window
  parsers as local mode. Remote output has `source: "cliproxy"`; the existing JSON
  schema, derived quota state, and presentation fields are unchanged.
- The proxy task selects Codex and Claude Code. Use `--provider` with manual commands
  to restrict the selection; providers without remote credentials remain visible
  as unavailable.
- This reports actual upstream subscription quotas, **not proxy request/token
  counters**. The observability usage API is not integrated in this PoC.
- Claude quota requests are limited to one successful refresh per five minutes
  within a running session. HTTP 429 honors upstream `Retry-After` (minimum one
  minute; default 15 minutes). Transient quota/discovery failures retain sanitized
  cached windows as stale for at most one hour; authentication rejection discards
  cached usage. Discovery failures also pause management requests for at least
  five minutes, or for `Retry-After` when the management API returns HTTP 429.
  The remote cache is **in memory only**, isolated by server session and exposed
  account identity/revision metadata. If a credential is replaced without any
  identity or revision metadata changing, restart `watch` to discard old state.
  Restarting `watch`, or repeatedly invoking `once`/`json`, does not share cooldowns
  or cached data. Prefer a long-running `watch`, or `json --interval` for widgets,
  rather than rapid repeated polls.
- Management-key rejection and upstream credential rejection produce distinct,
  redacted diagnostics; upstream response bodies are never printed.
- Automated mock-HTTP tests cover every provider, credential selection,
  token placeholders, and failure cases. Live Codex and Claude quotas were
  verified using the Doppler-backed configuration.

## Credentials (local mode)

Secrets are read but never written or printed.

### Codex

Lookup order:

1. `LLM_USAGE_CODEX_ACCESS_TOKEN` and optional `LLM_USAGE_CODEX_ACCOUNT_ID`
2. `LLM_USAGE_CODEX_AUTH_FILE`
3. `$PI_CODING_AGENT_DIR/auth.json` when `PI_CODING_AGENT_DIR` is set
4. `~/.pi/auth.json`
5. `~/.codex/auth.json`

The discovered credential must be an OAuth credential. Log in again with Codex or Pi when it expires. When the upstream response omits a window (currently the Codex 5h window), the dashboard retains a muted `unavailable` row; it returns automatically when supplied again.

### Claude Code

Claude Code authentication mirrors the Codex lookup order, but uses a Claude Code OAuth access token from `~/.claude/.credentials.json` (or macOS Keychain):

1. `LLM_USAGE_CLAUDE_CODE_ACCESS_TOKEN`
2. `LLM_USAGE_CLAUDE_CODE_AUTH_FILE`
3. `~/.claude/.credentials.json`
4. macOS Keychain entries whose service starts with
   `Claude Code-credentials` (enumerated via `security`; the freshest
   unexpired token wins).

The token is sent as a `Bearer` token to Anthropic's internal OAuth usage endpoint. Rejected credentials (for example, an `ANTHROPIC_API_KEY` instead of an OAuth session) remain unavailable with a clear message.

> [!NOTE]
> The Claude Code usage endpoint is undocumented and may change or rate-limit aggressively. Successful usage is cached without credentials or response bodies under `$XDG_CACHE_HOME/llm-usage` (or `~/.cache/llm-usage`) and refreshed at most every five minutes. Rate limits pause requests for `Retry-After` or 15 minutes by default. Retryable failures keep cached windows visible with a stale age for at most 60 minutes; authentication failures never use stale data.

## Exit status

`once` and `json` exit `0` when at least one selected provider returns usage, otherwise `1`. `json --output` also exits `1` when the file cannot be written. Unavailable providers remain in text and JSON output with a redacted error. `watch` and `json --interval` keep retrying on later refreshes.

## JSON contract

```json
{
  "schema_version": 2,
  "fetched_at": 1783871200,
  "providers": [
    {
      "provider": "codex",
      "status": "ok",
      "available": true,
      "plan": "plus",
      "source": "oauth",
      "windows": [
        {
          "label": "5h",
          "status": "ok",
          "used_percent": 42,
          "reset_at": 1783874800,
          "window_seconds": 18000
        }
      ],
      "fetched_at": 1783871200,
      "display": {
        "name": "Codex",
        "exhausted": false,
        "capacity_used_percent": 42,
        "windows": [
          {
            "label": "5h",
            "used_percent": 42,
            "reset_at": 1783874800
          }
        ],
        "limiting_window": {
          "label": "5h",
          "used_percent": 42,
          "reset_at": 1783874800
        },
        "next_reset_at": 1783874800
      }
    }
  ],
  "best_available": {
    "provider": "codex",
    "capacity_used_percent": 42
  },
  "presentation": {
    "summary": "Codex 42% 5h ↻2h",
    "severity": "ok",
    "providers": [
      {
        "provider": "codex",
        "label": "Codex       42% 5h ↻2h",
        "visible": true
      }
    ],
    "freshness": "Updated 14:03:22 · ↻ = reset in"
  }
}
```

Provider and window `status` values are:

- `ok`: usage was fetched and the quota is usable.
- `stale`: cached provider usage remains usable, but its latest refresh failed or was throttled.
- `rate_limited`: a window reached 100% or the provider marked it rate-limited; provider status follows when any window is rate-limited.
- `unavailable`: provider usage could not be fetched, or an expected window was absent from the response.

`used_percent` remains numeric. `reset_at` and `fetched_at` are Unix timestamps in seconds, and `window_seconds` is a numeric duration in seconds. Optional fields are omitted when unavailable. Provider errors remain redacted and contain no credentials or upstream response bodies.

### Derived quota state

`display` and `best_available` are derived from the raw fields above so status
UIs do not reimplement quota semantics. They add no new information and never
change the meaning of a raw field.

`presentation.summary` uses compact provider names (`Codex`, `Claude`, `Gemini`),
while `presentation.providers[*].label` keeps the full provider names shown
below.

Per-provider `display`:

- `name`: human-readable provider label (`Codex`, `Claude Code`, `Gemini`).
  Unknown provider IDs fall back to the ID itself.
- `exhausted`: `true` only when provider `status` is `rate_limited`. An
  `unavailable` provider is not exhausted; check `status` for that case.
- `capacity_used_percent`: integer 0–100, the limiting window's `used_percent`,
  rounded (selection rule below). It is `100` whenever provider
  `status` is `rate_limited`, even if no window reached 100%. Omitted when the
  provider is `unavailable` or has no window with a usage value.
- `windows`: every window that is not `unavailable` and reports usage, in
  response order, with the rounded integer `used_percent`; the raw values stay
  in the top-level `windows`. Omitted when empty.
- `limiting_window`: a `rate_limited` window first, otherwise the shortest
  usable window (not necessarily the highest `used_percent`). Ties keep
  response order. `used_percent` here is the
  rounded integer; the raw value stays in `windows`. Omitted when no window
  reports usage.
- `next_reset_at`: soonest `reset_at` among windows that are not
  `unavailable`. Omitted when no such window has a reset.

Top-level `best_available` is the provider whose `status` is not `unavailable`
with the lowest `capacity_used_percent`, with snapshot order breaking ties. A
`stale` provider stays eligible because cached usage is still usable. A
provider with no comparable capacity (no windows, or only `unavailable`
windows) is skipped. It is `null` when no provider qualifies, and it may point
at a `rate_limited` provider at `100` when that is the only one left, so check
`exhausted` before treating it as usable.

### Presentation

`presentation` is compact human-facing status text for any widget or
dashboard. It is UI-agnostic: no colors, no markup, no shell, and it never
invokes a UI. Raw and derived values stay available alongside it, so a
consumer that wants its own wording can ignore this block entirely.

- `summary`: every visible provider on one line, joined with ` · `. It is
  `no usage data` when nothing is visible.
- `severity`: semantic only — `ok`, `warning`, `critical`, or `unknown`.
  Consumers choose colors. It describes `best_available`: `unknown` with no
  best provider, `critical` at 90% or more, `warning` at 70% or more,
  otherwise `ok`. These are the same thresholds the terminal dashboard
  colors use. A single exhausted provider does not make the snapshot
  `critical` while another provider still has room.
- `providers[]`: one entry per provider in snapshot order, with the stable
  `provider` ID, a `label`, and `visible`.
- `freshness`: update time plus the `↻` and `≈` legend. The clock is `fetched_at`
  rendered in the machine's local timezone, so it is not a stable value.

A `label` is the provider name padded to a fixed column, then its status. The
status lists every usable window, while `summary` keeps only the limiting one:

| Provider state | Status text |
| --- | --- |
| usable | `42% 5h ↻2h · 12% 7d ↻3d` — usage, window, reset in, per window |
| `stale` | same, plus ` ≈` |
| `rate_limited` | same, with each window's real usage; check `exhausted` |
| no comparable capacity | `no usage data` |
| `unavailable` | `unavailable` |

`↻` durations use the largest whole unit (`7d`, `3h`, `12m`, `30s`, `now`).
`visible` is `true` when a provider reports usable capacity, so compact
widgets can drop noise while fuller UIs still render every entry.

`schema_version` changes only for breaking field removals, type changes, or semantic changes. New optional fields may be added without changing it. Version 2 adds the `stale` provider status so cached usage is distinct from unavailable usage. It retains `available` and `limit_reached` for existing consumers; new consumers should use `status` instead. `display`, `best_available`, and `presentation` are additive derivations of those fields, so they do not change the version.
