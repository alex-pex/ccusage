# Cursor Agent Data Source

ccusage reads Cursor Agent usage from the local Cursor SQLite database (`state.vscdb`). This covers both the Cursor IDE Agent mode and the `cursor-agent` CLI, which share the same storage.

## Focused Views

::: code-group

```bash [bunx (Recommended)]
bunx ccusage cursor --help
```

```bash [npx]
npx ccusage@latest cursor --help
```

```bash [pnpm]
pnpm dlx ccusage cursor --help
```

:::

## Data Source

The adapter reads Agent sessions from `state.vscdb` in Cursor's global storage directory. Token counts come from `bubbleId:*` rows in the `cursorDiskKV` table. Session metadata comes from matching `composerData:*` rows where `unifiedMode` is `agent`.

When local token counts are missing (for example with Cursor privacy or ghost mode), ccusage falls back to the Cursor dashboard usage API. It reads your local `cursorAuth/accessToken` from `state.vscdb` and fetches paginated usage events from `https://cursor.com/api/dashboard/get-filtered-usage-events`. This requires network access and a logged-in Cursor session. Use `--offline` to skip the API fallback.

```text
~/Library/Application Support/Cursor/User/globalStorage/state.vscdb   # macOS
~/.config/Cursor/User/globalStorage/state.vscdb                       # Linux
%APPDATA%/Cursor/User/globalStorage/state.vscdb                       # Windows

~/.cursor/projects/*/agent-transcripts/{sessionId}/   # workspace mapping
~/.cursor/ai-tracking/ai-code-tracking.db             # model attribution
```

## Report Views

| Focused view             | Description                         | See also                                |
| ------------------------ | ----------------------------------- | --------------------------------------- |
| `ccusage cursor daily`   | Aggregate usage by date             | [Daily Usage](/guide/daily-reports)     |
| `ccusage cursor monthly` | Aggregate usage by month            | [Monthly Usage](/guide/monthly-reports) |
| `ccusage cursor session` | Group usage by Cursor session IDs   | [Session Usage](/guide/session-reports) |

These views support `--json` for structured output, `--compact` for narrow terminals, and `--offline` for cached pricing data.

## What Gets Calculated

- **Token usage** — input and output tokens from Cursor bubble records when available.
- **Precomputed cost** — `usageData.default.costInCents` from composer metadata when token counts are missing.
- **Pricing** — costs are calculated from LiteLLM pricing data using the reported model name.

## Environment Variables

| Variable                 | Description                                                                 |
| ------------------------ | --------------------------------------------------------------------------- |
| `CURSOR_GLOBAL_STORAGE`  | Path to `state.vscdb`, a `globalStorage/` directory, or comma-separated list |
| `CURSOR_DATA_DIR`        | Cursor data root (default: `~/.cursor`) for projects and ai-tracking        |
| `LOG_LEVEL`              | Adjust verbosity (0 silent ... 5 trace)                                     |

See [Environment Variables](/guide/environment-variables) for shared ccusage configuration.

## Troubleshooting

::: details No Cursor Agent usage data found
Cursor may store zero token counts locally when privacy or ghost mode is enabled. ccusage does not estimate tokens from agent transcripts.

When online, ccusage also queries the Cursor dashboard usage API using your local session token. Ensure you are logged into Cursor and that `state.vscdb` is readable. Use `--offline` to skip the network fallback.

Close Cursor or rely on read-only access if the database is locked.
:::

::: details Costs showing as $0.00
If a model is not in LiteLLM's database, the cost will be $0.00. Use `CCUSAGE_MODEL_ALIASES` to map Cursor model names to priced models.
:::
