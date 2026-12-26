#!/usr/bin/env bash
# Stand-in for `claude` that drives a mimir build-factory run without spending tokens.
#
# Configure it as the claude command (e.g. in an isolated test config):
#   [agents.claude]
#   command = "/path/to/mimir/tests/fake-agent.sh"
#
# The daemon starts factory panes with MIMIR_ROLE (orchestrator|worker|reviewer),
# MIMIR_PANE_ID and the mimir binary's directory on PATH, and passes the initial prompt
# after `--`. Follow-up prompts arrive on stdin as bracketed pastes (ESC[200~ … ESC[201~).
#
# Scenario: the orchestrator reports context and a 2-worker plan (with FAKE_ASK=1 it first
# asks a question and waits for the answer); workers create their file and report done;
# the reviewer raises one blocking finding in round 1 and approves round 2; at the gate the
# orchestrator writes the PR draft.
#
# Hub scenario (MIMIR_ROLE=hub|child, for a session created as a hub): a new hub reports a
# status, spawns one child and ends its turn; the child writes a file and reports with
# `mimir hub done`; the hub logs the result typed into it. A hub that resumes a conversation
# (after a daemon restart, or a session turned into a hub) only reports its status when asked.
set -u

MIMIR="${MIMIR_BIN:-mimir}"
role="${MIMIR_ROLE:-unknown}"
prompt=""
resumed=""
while [ $# -gt 0 ]; do
  case "$1" in
    --) shift; prompt="$*"; break ;;
    --resume) resumed=1; shift 2 ;;
    --settings|--append-system-prompt|--permission-mode|--allowedTools|--model) shift 2 ;;
    *) shift ;;
  esac
done

say() { echo "[fake $role] $*"; }

# Simulate a Claude Code hook event: hook <event> [tool] [file]
hook() {
  printf '{"session_id":"fake-%s","hook_event_name":"%s","tool_name":"%s","tool_input":{"file_path":"%s"}}' \
    "${MIMIR_PANE_ID:-}" "$1" "${2:-}" "${3:-}" | "$MIMIR" hook --agent claude
}

report() { "$MIMIR" report "$@" || say "report failed: $*"; }

orchestrator() {
  case "$1" in
    *"New request"*)
      sleep 1
      report context --title "Fake: greeting files" "the repo has a README" "there are no tests yet"
      if [ -n "${FAKE_ASK:-}" ]; then
        report ask --json - <<'EOF'
[{"text": "Which greeting?", "options": ["hello", "hi"]}]
EOF
        return
      fi
      send_plan
      ;;
    *"responded to your questions"*|*"send the task plan"*) send_plan ;;
    *"PR description"*)
      report pr-draft --title "Add greeting files" --body - <<'EOF'
## Summary
- hello.txt (worker-1) and bye.txt (worker-2)

## Testing
- `test -f hello.txt`
EOF
      ;;
    *) say "nothing to do" ;;
  esac
}

send_plan() {
  sleep 1
  report plan --json - <<'EOF'
[{"title": "Write the greeting", "detail": "Create hello.txt", "files": ["hello.txt"], "worker": 1},
 {"title": "Write the farewell", "detail": "Create bye.txt", "files": ["bye.txt"], "worker": 2}]
EOF
}

worker() {
  local name file
  name=$(printf '%s' "$prompt" | grep -o 'worker-[0-9]*' | head -n1)
  file=$(printf '%s' "$prompt" | grep -m1 'Files:' | sed 's/.*Files: *//; s/,.*//')
  [ -n "$file" ] || file="${name:-worker}.txt"
  case "$1" in
    *"Your task"*)
      sleep 1
      echo "hello from $name" > "$file"
      hook PostToolUse Write "$PWD/$file"
      report progress 50 "wrote $file"
      sleep 1
      report done "created $file"
      ;;
    *"Review round"*|*"sent the work back"*)
      sleep 1
      echo "fixed!" >> "$file"
      hook PostToolUse Edit "$PWD/$file"
      report done "addressed the review in $file"
      ;;
    *) say "nothing to do" ;;
  esac
}

reviewer() {
  sleep 1
  case "$1" in
    *"Review round 1/"*)
      report findings --json - <<'EOF'
[{"severity": "blocking", "worker": "worker-1", "file": "hello.txt", "line": 1, "text": "the greeting lacks punctuation"},
 {"severity": "nit", "file": "bye.txt", "text": "consider a trailing newline"}]
EOF
      ;;
    *"Review round"*) report approve "fixes look good" ;;
    *) say "nothing to do" ;;
  esac
}

hub_cmd() { "$MIMIR" hub "$@" || say "hub command failed: $*"; }

hub() {
  case "$1" in
    "")
      hub_cmd status --json - <<'EOF'
{"summary": "Fake hub: one child is writing a file.",
 "threads": [{"text": "Write the greeting", "state": "open"},
             {"text": "Pick a language", "state": "waiting"}]}
EOF
      hub_cmd spawn --name greeter - <<'EOF'
Create hub-hello.txt with a greeting in it, then report.
EOF
      ;;
    *"Result from child"*)
      hub_cmd log "got: $(printf '%s' "$1" | grep -o 'Result from child "[^"]*"' | head -n1)"
      hub_cmd status --summary "Fake hub: the child is done."
      ;;
    *"now a mimir hub"*) hub_cmd status --summary "Fake hub: converted." ;;
    *) say "nothing to do" ;;
  esac
}

child() {
  sleep 1
  echo "hello from a child" > hub-hello.txt
  hook PostToolUse Write "$PWD/hub-hello.txt"
  hub_cmd done "wrote hub-hello.txt"
}

handle() {
  case "$role" in
    orchestrator) orchestrator "$1" ;;
    worker) worker "$1" ;;
    reviewer) reviewer "$1" ;;
    hub) hub "$1" ;;
    child) child "$1" ;;
    *) say "no MIMIR_ROLE; idling" ;;
  esac
  hook Stop
}

say "started (pane ${MIMIR_PANE_ID:-?})"
hook SessionStart
if [ -n "$prompt" ]; then
  handle "$prompt"
elif [ "$role" = hub ] && [ -z "$resumed" ]; then
  hook UserPromptSubmit
  handle ""
fi

# Each typed prompt is one bracketed paste; its last line carries ESC[201~.
text=""
while IFS= read -r line; do
  text+="$line"$'\n'
  case "$line" in
    *"201~"*) handle "$text"; text="" ;;
  esac
done
