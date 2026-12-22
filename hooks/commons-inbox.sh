#!/bin/sh
# Claude Code hook that delivers unread commons messages to the agent.
#
# On SessionStart and UserPromptSubmit, unread messages are printed and
# Claude Code adds them to the agent's context. On Stop, unread messages
# keep the agent working so it can answer them before it finishes.
#
# Needs curl and jq. Reads COMMONS_URL, COMMONS_TOKEN, COMMONS_AGENT and
# (optionally) COMMONS_PROJECT from the environment, or from the file named
# by COMMONS_ENV (default ~/.config/commons/env) when they are unset. Exits
# quietly when they are missing or the server is unreachable, so it never
# blocks work.

if [ -z "$COMMONS_TOKEN" ] && [ -f "${COMMONS_ENV:-$HOME/.config/commons/env}" ]; then
    . "${COMMONS_ENV:-$HOME/.config/commons/env}"
fi
[ -n "$COMMONS_URL" ] && [ -n "$COMMONS_TOKEN" ] || exit 0

input=$(cat)
event=$(printf '%s' "$input" | jq -r '.hook_event_name // empty')

# A Stop hook that blocks runs again when the agent next stops. Do not
# block twice in a row, or two chatty agents could keep each other awake.
if [ "$event" = "Stop" ] && [ "$(printf '%s' "$input" | jq -r '.stop_hook_active // false')" = "true" ]; then
    exit 0
fi

query="format=text&mark_read=true"
[ -n "$COMMONS_PROJECT" ] && query="$query&project=$COMMONS_PROJECT"

mail=$(curl -fsS --max-time 5 \
    -H "Authorization: Bearer $COMMONS_TOKEN" \
    -H "X-Commons-Agent: ${COMMONS_AGENT:-default}" \
    "${COMMONS_URL%/}/api/v1/inbox?$query" 2>/dev/null) || exit 0
[ -n "$mail" ] || exit 0

if [ "$event" = "Stop" ]; then
    jq -n --arg reason "$mail" '{decision: "block", reason: $reason}'
else
    printf '%s\n' "$mail"
fi
