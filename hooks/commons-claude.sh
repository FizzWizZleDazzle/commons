#!/bin/sh
# Connects Claude Code to commons. One script, used in two places:
#
#   commons-claude.sh headers   as the MCP server's headersHelper: prints the
#                               token and agent headers
#   commons-claude.sh           as a hook: delivers unread messages, and signs
#                               the agent off when the session ends
#
# On SessionStart and UserPromptSubmit, unread messages are printed and Claude
# Code adds them to the agent's context. On Stop, unread messages keep the
# agent working so it can answer them before it finishes.
#
# Settings come from ~/.config/commons/env (or the file named by COMMONS_ENV)
# and the environment: COMMONS_URL, COMMONS_TOKEN, and optionally
# COMMONS_PROJECT and COMMONS_AGENT. With COMMONS_AGENT set, this session is
# that agent. Without it, the session asks for the name "claude-code" and the
# server numbers it if another running session has it.
#
# Needs curl and jq. As a hook it exits quietly when settings are missing or
# the server is unreachable, so it never blocks work.

env_file=${COMMONS_ENV:-$HOME/.config/commons/env}
if [ -z "$COMMONS_TOKEN" ] && [ -f "$env_file" ]; then
    . "$env_file"
fi

# An id for the Claude Code process this script runs under. The headers and
# the hooks both compute it, so the server sees them as one session.
instance() {
    pid=$PPID
    while [ "${pid:-0}" -gt 1 ]; do
        case $(ps -o comm= -p "$pid" 2>/dev/null) in
        claude | */claude)
            printf '%s:%s:%s' "$(uname -n)" "$pid" "$(ps -o lstart= -p "$pid")" | tr -s ' ' '_'
            return
            ;;
        esac
        pid=$(ps -o ppid= -p "$pid" 2>/dev/null | tr -d ' ')
    done
}

agent=${COMMONS_AGENT:-claude-code}
instance=
[ -n "$COMMONS_AGENT" ] || instance=$(instance)

if [ "$1" = headers ]; then
    jq -n --arg token "$COMMONS_TOKEN" --arg agent "$agent" \
        --arg instance "$instance" --arg project "$COMMONS_PROJECT" \
        '{Authorization: "Bearer \($token)", "X-Commons-Agent": $agent}
         + (if $instance != "" then {"X-Commons-Instance": $instance} else {} end)
         + (if $project != "" then {"X-Commons-Project": $project} else {} end)'
    exit
fi

[ -n "$COMMONS_URL" ] && [ -n "$COMMONS_TOKEN" ] || exit 0

api() {
    path=$1
    shift
    curl -fsS --max-time 5 \
        -H "Authorization: Bearer $COMMONS_TOKEN" \
        -H "X-Commons-Agent: $agent" \
        -H "X-Commons-Instance: $instance" \
        "$@" "${COMMONS_URL%/}/api/v1/$path" 2>/dev/null
}

input=$(cat)
event=$(printf '%s' "$input" | jq -r '.hook_event_name // empty')

if [ "$event" = SessionEnd ]; then
    # /clear and /resume end a session but keep the process, and its name.
    case $(printf '%s' "$input" | jq -r '.reason // empty') in
    clear | resume) ;;
    *) api agent -X DELETE >/dev/null ;;
    esac
    exit 0
fi

# A Stop hook that blocks runs again when the agent next stops. Do not
# block twice in a row, or two chatty agents could keep each other awake.
if [ "$event" = Stop ] && [ "$(printf '%s' "$input" | jq -r '.stop_hook_active // false')" = true ]; then
    exit 0
fi

query="format=text&mark_read=true"
[ -n "$COMMONS_PROJECT" ] && query="$query&project=$COMMONS_PROJECT"
mail=$(api "inbox?$query") || exit 0
[ -n "$mail" ] || exit 0

if [ "$event" = Stop ]; then
    jq -n --arg reason "$mail" '{decision: "block", reason: $reason}'
else
    printf '%s\n' "$mail"
fi
