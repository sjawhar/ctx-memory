# Slack Web API shapes

Captured on `2026-12-06T08:55:24Z`, as printed by `date -u +%Y-%m-%dT%H:%M:%SZ` during the command.
The capture used `curl` through the secrets broker with `LEGION_SLACK_BOT_TOKEN`.
Each of the four response bodies had `ok: true` before selection or redaction.
The first member channel had a thread in its last 50 messages. No next-channel fallback was needed.

Every string **value** becomes `redacted` before any response reaches a file.
The capture retains numbers, booleans, nulls, object keys, and nesting.
The list retains the selected channel. The history retains one thread parent and one plain message.
The replies retain the parent and the first reply. The info response retains its full shape.
The command never writes an unredacted response or a credential.

## Capture command

A scratch directory under `$TMPDIR` held the script and its redacted output.
The command was:

```sh
agent-secrets LEGION_SLACK_BOT_TOKEN \
  --reason "INFRA-8167: capture the shapes of Slack conversations.list, conversations.history, conversations.replies and conversations.info for public test fixtures; every string is replaced before any response is written" \
  --wait 0s -- bash "$d/capture.sh" "$d"
```

`capture.sh` contained:

```bash
#!/usr/bin/env bash
set -o pipefail
out=$1
k=$LEGION_SLACK_BOT_TOKEN
unset LEGION_SLACK_BOT_TOKEN
get() { printf 'Authorization: Bearer %s' "$k" | curl -fsS -H @- "https://slack.com/api/$1"; }
checked() { printf '%s' "$1" | jq -e '.ok == true' >/dev/null 2>&1; }
red() { jq 'walk(if type == "string" then "redacted" else . end)'; }
list=$(get 'conversations.list?types=public_channel&exclude_archived=true&limit=200') || exit 1
checked "$list" || { printf '%s\n' 'conversations.list did not return ok:true' >&2; exit 1; }
selected=0
attempted=0
while IFS= read -r c; do
    attempted=$((attempted + 1))
    hist=$(get "conversations.history?channel=$c&limit=50") || exit 1
    checked "$hist" || { printf '%s\n' 'conversations.history did not return ok:true' >&2; exit 1; }
    t=$(printf '%s' "$hist" | jq -r '[.messages[] | select((.reply_count // 0) > 0)][0].ts // empty') || exit 1
    if [ -n "$t" ]; then
        selected=1
        break
    fi
done < <(printf '%s' "$list" | jq -r '.channels[] | select(.is_member) | .id')
[ "$selected" = 1 ] || { printf '%s\n' 'No member channel in this page has a thread in its last 50 messages' >&2; exit 1; }
replies=$(get "conversations.replies?channel=$c&ts=$t&limit=2") || exit 1
checked "$replies" || { printf '%s\n' 'conversations.replies did not return ok:true' >&2; exit 1; }
info=$(get "conversations.info?channel=$c") || exit 1
checked "$info" || { printf '%s\n' 'conversations.info did not return ok:true' >&2; exit 1; }
printf '%s' "$hist" | jq -e 'any(.messages[]; .reply_count == null and .thread_ts == null and .subtype == null)' >/dev/null || { printf '%s\n' 'Selected history has no plain message' >&2; exit 1; }
printf '%s' "$replies" | jq -e '.messages | length >= 2' >/dev/null || { printf '%s\n' 'Selected replies has no reply' >&2; exit 1; }
printf '%s' "$list" | jq --arg c "$c" '{ok, channels: [.channels[] | select(.id == $c)], response_metadata}' | red > "$out/conversations.list.json" || exit 1
printf '%s' "$hist" | jq '{ok, has_more, pin_count, channel_actions_ts, channel_actions_count, response_metadata, messages: ([.messages[] | select((.reply_count // 0) > 0)][0:1] + [.messages[] | select(.reply_count == null and .thread_ts == null and .subtype == null)][0:1])}' | red > "$out/conversations.history.json" || exit 1
printf '%s' "$replies" | jq '{ok, has_more, messages: .messages[0:2]}' | red > "$out/conversations.replies.json" || exit 1
printf '%s' "$info" | red > "$out/conversations.info.json" || exit 1
printf 'member channels examined: %s\n' "$attempted"
printf '%s\n' 'Slack bodies: ok:true for conversations.list, conversations.history, conversations.replies, conversations.info'
date -u +%Y-%m-%dT%H:%M:%SZ
jq '[.. | strings | select(. != "redacted")] | length' "$out"/*.json
```

The last command printed `0` for each of the four files.

## Stand-in data

`tests/support/fake_slack.rs` reuses these shapes with invented channels, users, messages, and times.
It computes thread fields from replies visible at the test's clock.
It clears pagination cursors and sets `has_more: false` so the captured `redacted` cursor is not followed.
The captures themselves remain unchanged.

`users.info` is explicitly invented, not captured.
The earlier capture token returned `missing_scope`.
The stand-in uses Slack's documented shape:

```json
{"ok": true, "user": {"id": "U0EXAMPLE01", "name": "alice", "real_name": "Alice Example", "profile": {"display_name": "Alice", "real_name": "Alice Example"}}}
```
