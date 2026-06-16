# Cursor Agent Source

Data sources:

```text
${CURSOR_GLOBAL_STORAGE:-platform default}/state.vscdb
${CURSOR_DATA_DIR:-~/.cursor}/
```

Default `state.vscdb` locations:

- macOS: `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`
- Linux: `~/.config/Cursor/User/globalStorage/state.vscdb`
- Windows: `%APPDATA%/Cursor/User/globalStorage/state.vscdb`

Commands:

```sh
ccusage cursor daily
ccusage cursor monthly
ccusage cursor session
ccusage cursor daily --json
```

## Record Shape

Cursor stores Agent sessions in the SQLite `cursorDiskKV` table inside `state.vscdb`:

- `composerData:{composerId}` — session metadata. Only rows with `unifiedMode == "agent"` are loaded.
- `bubbleId:{composerId}:{bubbleId}` — per-turn token usage in `tokenCount.inputTokens` and `tokenCount.outputTokens`.

Optional enrichment:

- `~/.cursor/projects/*/agent-transcripts/{composerId}/` — maps sessions to workspace folders.
- `~/.cursor/ai-tracking/ai-code-tracking.db` — model attribution by `conversationId`.

When bubbles report zero tokens, ccusage falls back to `composerData.usageData.default.costInCents` as precomputed cost.

When local data is still empty (for example with privacy or ghost mode), ccusage queries the Cursor dashboard usage API using `cursorAuth/accessToken` from the same `state.vscdb` file. Use `--offline` to skip the network fallback.

## Limitations

- Cursor privacy or ghost mode may store `{0, 0}` token counts locally. ccusage does not estimate tokens from transcript text.
- Agent IDE and `cursor-agent` CLI share the same `state.vscdb` source.
