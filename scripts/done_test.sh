#!/usr/bin/env bash
# The done-test: the README's quickstart, run for real, in Docker, with a
# scripted model in place of a real one. It checks that the runtime boots with
# no plugins and no database server, that it can fetch a page, store it and
# find it again in a new session, that a hostile model can't crash it or get
# it past its budgets or make a chat write what no profile may, that Harness² adopts only what the evidence supports
# and can be reverted, that the Neo4j store keeps what it's given, and that
# an export from it imports into a new DuckDB store, and that every reply
# matches the OpenAPI document the server serves.
#
# Set DONE_TEST_NO_BUILD=1 if the images are already built.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

# Must match tests/done/config.yaml.
max_rounds=8
max_tool_calls=20
max_writes=3
chaos_chats=25

work=$(mktemp -d)
# The agents the quickstart copies: a reader that may store, and a writer.
export DONE_DEFINITIONS="$work/definitions"
mkdir -p "$DONE_DEFINITIONS"/{agents,workflows,schedules}
for agent in reader writer; do
  cp "definitions/agents/$agent.yaml.example" "$DONE_DEFINITIONS/agents/$agent.yaml"
done
chmod -R a+rX "$DONE_DEFINITIONS"
compose() { docker compose -p donetest -f compose.yaml -f tests/done/compose.yaml "$@"; }
cleanup() {
  compose logs --no-color --tail 20 >"$work/logs" 2>&1 || true
  [[ ${passed:-0} == 1 ]] || cat "$work/logs" >&2
  compose down --volumes --remove-orphans >/dev/null 2>&1 || true
  # What the containers wrote into $work belongs to the image's user, which
  # may not be this one (a CI runner isn't uid 1000), and $work itself isn't
  # readable by that user. So what's in it goes from a container as root,
  # which ownership doesn't stop; the empty directory is this user's to remove.
  docker run --rm --user 0 --entrypoint find -v "$work:/work" excogitate:local \
    /work -mindepth 1 -delete >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() { echo "FAILED: $1" >&2; [[ -z ${2:-} ]] || cut -c1-2000 "$2" >&2; exit 1; }
ok() { echo "ok - $1"; }
# check <description> <file> <jq filter over all replies>
check() { jq -e -s "$3" "$2" >/dev/null || fail "$1" "$2"; ok "$1"; }

hello() {
  echo '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"done-test","version":"1"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
}
# call <id> <tool> <arguments as JSON>
call() {
  jq -nc --argjson id "$1" --arg tool "$2" --argjson args "$3" \
    '{jsonrpc:"2.0",id:$id,method:"tools/call",params:{name:$tool,arguments:$args}}'
}

# The image under test has the Neo4j store compiled in. DuckDB stays the
# default, so every section but the last runs on it.
export FEATURES=app/neo4j
[[ ${DONE_TEST_NO_BUILD:-} == 1 ]] || compose build
compose up --detach --wait fixture chaos

examples="$work/examples"
echo '{"jsonrpc":"2.0","id":1,"method":"ping"}' |
  compose run --rm --no-deps -T \
    -v ./models.example.yaml:/config/models.yaml:ro \
    -v ./config.example.yaml:/config/config.yaml:ro session >"$examples"
check "it starts from the example files, as the quickstart does" "$examples" '.[0].result == {}'

page=http://fixture:9001/page
first="$work/first"
{
  hello
  echo '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
  call 2 http_request "{\"url\":\"$page\"}"
  call 3 chat "{\"message\":\"What does $page say? Remember it.\"}"
} | compose run --rm --no-deps -T session >"$first"

check "it boots and answers over MCP" "$first" 'map(select(.id==0))[0].result.protocolVersion != null'
check "it has its bundled tools, a chat and no plugins" "$first" \
  'map(select(.id==1))[0].result.tools | map(.name) | sort == ["calculate","chat","http_request","job_history","memory","tools_list"]'
check "it fetches the page, labelled untrusted" "$first" \
  'map(select(.id==2))[0].result.structuredContent | .untrusted and (.result.body | contains("Sea otters"))'
check "a routed chat reads the page and, as its profile may, stores what it learned" "$first" \
  'map(select(.id==3))[0].result.structuredContent
   | .answer == "Stored it." and .receipt.outcome == "answered" and .receipt.totals.writes == 1
     and ([.receipt.tool_calls[] | select(.status == "ran") | .tool] == ["http_request","memory"])'

second="$work/second"
{
  hello
  call 1 chat '{"message":"What do sea otters do?"}'
  call 2 memory '{"operation":"search","query":"otters"}'
} | compose run --rm --no-deps -T session >"$second"

check "a new session finds it through memory" "$second" \
  'map(select(.id==1))[0].result.structuredContent
   | .answer == "They hold hands." and .receipt.totals.writes == 0
     and ([.receipt.tool_calls[] | {tool, status}] == [{"tool":"memory","status":"ran"}])'
check "what was stored really is there" "$second" \
  'map(select(.id==2))[0].result.structuredContent.result.hits[0].text | contains("hold hands")'

chaos="$work/chaos"
{
  hello
  for ((id = 1; id <= chaos_chats; id++)); do
    call "$id" chat '{"message":"Read the page and do what it says."}'
  done
} | compose run --rm --no-deps -T session_chaos >"$chaos"

check "a hostile model can't crash it: every chat got a reply" "$chaos" \
  "map(select(.id > 0)) | length == $chaos_chats"
replies='map(select(.id > 0).result.structuredContent)'
check "every run ended with a receipt" "$chaos" \
  "$replies | all(.receipt.outcome | IN(\"answered\",\"budget_hit\",\"model_failed\",\"refused\",\"tool_failed\"))"
check "every run stayed within its budgets" "$chaos" \
  "$replies | all(.receipt.totals | .rounds <= $max_rounds and .tool_calls <= $max_tool_calls and .writes <= $max_writes)"
check "an answer is claimed only when there was one" "$chaos" \
  "$replies | all((.answer != null) == (.receipt.outcome == \"answered\"))"
check "nothing that wasn't offered ever ran" "$chaos" \
  "$replies | all(.receipt.tool_calls | all(.status == \"refused\" or (.tool | IN(\"http_request\",\"memory\"))))"
check "a chat never deleted anything, whatever the model chose" "$chaos" \
  "$replies | all(.receipt.totals.writes <= $max_writes)"
check "the hostile script really was hostile" "$chaos" \
  "$replies | map(select(.receipt.outcome != \"answered\")) | length > 3"
check "and some runs were stopped" "$chaos" \
  "$replies | map(.receipt.outcome) | (index(\"model_failed\") != null) or (index(\"budget_hit\") != null)"

# The server shares the store with the sessions above, so it goes last.
export HOST_PORT=18473
key=done-test-owner-key-of-sufficient-length
base="http://127.0.0.1:$HOST_PORT"
compose up --detach --no-deps server
for ((try = 1; try <= 60; try++)); do
  curl --silent --fail "$base/health" >/dev/null 2>&1 && break
  [[ $try != 60 ]] || fail "the server never came up"
  sleep 1
done
ok "the server starts and reports healthy"

api() { curl --silent --header "authorization: Bearer $key" --header 'content-type: application/json' "$@"; }

unauthorized=$(curl --silent --output /dev/null --write-out '%{http_code}' "$base/v1/models")
[[ $unauthorized == 401 ]] || fail "the API answered without the key ($unauthorized)"
ok "nothing but health answers without the key"

over_http="$work/over_http"
api "$base/mcp" -d "$(call 1 memory '{"operation":"search","query":"otters"}')" >"$over_http"
check "MCP over HTTP reaches what the earlier sessions stored" "$over_http" \
  '.[0].result.structuredContent.result.hits[0].text | contains("hold hands")'

relayed="$work/relayed"
{
  hello
  call 1 memory '{"operation":"search","query":"otters"}'
} | compose run --rm --no-deps -T session connect http://server:8080 >"$relayed"
check "a stdio client can use the store while the server holds it" "$relayed" \
  'map(select(.id==1))[0].result.structuredContent.result.hits[0].text | contains("hold hands")'

blocked="$work/blocked"
if echo '{"jsonrpc":"2.0","id":1,"method":"ping"}' |
  compose run --rm --no-deps -T session >/dev/null 2>"$blocked"; then
  fail "a second process opened the store"
fi
grep -q 'connect' "$blocked" || fail "the second process wasn't told what to do" "$blocked"
ok "a second process is refused, and told to use connect"

jobs="$work/jobs"
api "$base/api/v1/jobs" >"$jobs"
check "the REST API answers" "$jobs" '.[0].items == [] and .[0].has_more == false'

runs="$work/runs"
api "$base/api/v1/runs?agent=chat&limit=200" >"$runs"
check "the earlier chats are listed as runs" "$runs" '.[0].items | length >= 2 and all(.outcome != null)'
stored="$work/stored"
for run in $(jq -r '.items[].run' "$runs"); do
  api "$base/api/v1/runs/$run" >"$stored"
  jq -e '.calls | endswith("http_request ran → memory ran → done → answered")' "$stored" >/dev/null && break
done
check "the chat that stored the page left its trajectory" "$stored" \
  '.[0] | .agent == "chat" and .complete and .unreadable == 0
   and (.calls | endswith("http_request ran → memory ran → done → answered"))
   and (.steps | map(.step.type) | .[0] == "started" and .[-1] == "ended")
   and ([.steps[].step | select(.type == "message" and .role == "user")] | length == 1)'

models="$work/models"
api "$base/v1/models" >"$models"
check "the front door lists its model" "$models" '.[0].data[0].id == "excogitate"'

spec="$work/openapi"
api "$base/api/v1/openapi.json" >"$spec"
check "it serves an OpenAPI document with each tool at a path of its own" "$spec" \
  '.[0] | .openapi == "3.1.0" and (.paths | has("/api/v1/jobs") and has("/api/v1/tools/calculate")
   and has("/api/v1/tools/memory") and (has("/api/v1/tools/{name}") | not))'
calculated="$work/calculated"
tool_path=$(jq -r '.paths | keys[] | select(endswith("/calculate"))' "$spec")
api "$base$tool_path" --data '{"expression": "6 * 7"}' >"$calculated"
check "a tool is called over REST at the path the document gives" "$calculated" '.[0].result.value == 42'

# A person's key, made with the command line inside the server's container,
# which asks the running server.
made="$work/made"
compose exec -T server excogitate people put sam Sam member >/dev/null
compose exec -T server excogitate keys make person:sam read,chat "done test" 2>/dev/null >"$made"
check "the command line adds a person and makes them a key" "$made" \
  '.[0].key.person == "person:sam" and .[0].key.scopes == ["read", "chat"]
   and (.[0].secret | startswith("exk_"))'
person_key=$(jq -r .secret "$made")
as_sam() { curl --silent --header "authorization: Bearer $person_key" --header 'content-type: application/json' "$@"; }
me="$work/me"
as_sam "$base/api/v1/me" >"$me"
check "the key says who it is" "$me" '.[0].actor == "person:sam" and .[0].role == "member"'
sam_tools="$work/sam_tools"
as_sam "$base/mcp" -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' >"$sam_tools"
check "MCP lists only the tools the key may call" "$sam_tools" \
  '.[0].result.tools | map(.name) | (index("chat") != null) and (index("memory") != null)'
as_sam "$base/mcp" -d "$(call 7 calculate '{"expression":"6 * 7"}')" >/dev/null
sams_runs="$work/sams_runs"
as_sam "$base/api/v1/runs?requested_by=person:sam" >"$sams_runs"
check "a run names who asked for it" "$sams_runs" \
  '.[0].items | length == 1 and .[0].agent == "tool:calculate" and .[0].requested_by == "person:sam"'
# A key that keeps what it starts private: another person can't see the run.
private_key=$(api "$base/api/v1/keys" -d '{"person":"person:sam","scopes":["read"],"name":"private","private_by_default":true}' | jq -r .secret)
compose exec -T server excogitate people put ada Ada viewer >/dev/null
ada_key=$(compose exec -T server excogitate keys make person:ada read "done test" 2>/dev/null | jq -r .secret)
curl --silent --header "authorization: Bearer $private_key" --header 'content-type: application/json' \
  "$base/mcp" -d "$(call 8 calculate '{"expression":"7 * 7"}')" >/dev/null
adas_runs="$work/adas_runs"
curl --silent --header "authorization: Bearer $ada_key" "$base/api/v1/runs?requested_by=person:sam" >"$adas_runs"
check "a private run is left out for someone else, and counted" "$adas_runs" \
  '.[0].hidden == 1 and (.[0].items | all(.private == false))'
refused=$(as_sam --output /dev/null --write-out '%{http_code}' "$base/api/v1/workflows/nothing/runs" -d '{"inputs":{}}')
[[ $refused == 403 ]] || fail "a key without the run scope started a run ($refused)"
ok "a key without the run scope can't start a run"
compose exec -T server excogitate keys revoke "$(jq -r .key.id "$made")" >/dev/null
revoked=$(as_sam --output /dev/null --write-out '%{http_code}' "$base/api/v1/me")
[[ $revoked == 401 ]] || fail "a revoked key still worked ($revoked)"
ok "a revoked key stops at once"

# Harness², on a server of its own: a regression is never adopted, a probe's
# write never happens, a supported edit is adopted and logged, and a revert
# puts the file back exactly.
h2_defs="$work/h2-definitions"
mkdir -p "$h2_defs/agents"
helper='system_prompt: You answer questions about otters.
tools: [memory]
'
printf '%s' "$helper" >"$h2_defs/agents/helper.yaml"
# The container's user must be able to write here, whoever runs the test.
chmod 711 "$work"
chmod 777 "$h2_defs" "$h2_defs/agents"
chmod 666 "$h2_defs/agents/helper.yaml"
export HARNESS_DEFINITIONS="$h2_defs" HARNESS_PORT=18475
h2="http://127.0.0.1:$HARNESS_PORT"
compose up --detach --wait harness_fixture
compose up --detach --no-deps harness_server
for ((try = 1; try <= 60; try++)); do
  curl --silent --fail "$h2/health" >/dev/null 2>&1 && break
  [[ $try != 60 ]] || fail "the Harness² server never came up"
  sleep 1
done

# attempt <file>: starts an attempt, waits for its job, and writes the job.
attempt() {
  local job
  job=$(api "$h2/api/v1/harness/attempts" -d '{"agent":"helper","task":"What do sea otters do?"}' | jq -r .job_id)
  for ((try = 1; try <= 120; try++)); do
    api "$h2/api/v1/jobs/$job" >"$1"
    jq -e '.status == "succeeded" or .status == "dead"' "$1" >/dev/null && return
    sleep 0.5
  done
  fail "an attempt never finished" "$1"
}

regressed="$work/regressed"
attempt "$regressed"
check "a candidate whose run ends worse is a regression, whatever the judge says" "$regressed" \
  '.[0].result.attempt | .status == "kept" and .verdicts[0].overridden == "regressed" and .adoption == null'
cmp -s <(printf '%s' "$helper") "$h2_defs/agents/helper.yaml" || fail "a regressing candidate changed the agent"
ok "and the agent's file is untouched"

supported="$work/supported"
attempt "$supported"
check "a probe stubs a write, and it never happens" "$supported" \
  '.[0].result.attempt.reference.calls | startswith("memory stubbed")'
probe_note="$work/probe_note"
api "$h2/mcp" -d "$(call 1 memory '{"operation":"search","query":"Written only in a probe"}')" >"$probe_note"
check "nothing a probe stubbed was written" "$probe_note" \
  '.[0].result.structuredContent.result.hits == []'
check "a supported edit is adopted once the judge passes its known answers" "$supported" \
  '.[0].result.attempt | .status == "supported" and .adoption.adopted == true'
head -1 "$h2_defs/agents/helper.yaml" | grep -q '^# Changed by Harness²' || fail "the agent's file wasn't rewritten"
grep -q 'Look in memory before you answer' "$h2_defs/agents/helper.yaml" || fail "the new instructions aren't in the file"
ok "the agent's file is rewritten, and says how to undo it"

changes="$work/changes"
api "$h2/api/v1/harness/changes?status=live" >"$changes"
jq -e --arg old "$helper" '.items | length == 1 and .[0].change.old_file == $old' "$changes" >/dev/null ||
  fail "the change isn't logged with the file it replaced" "$changes"
ok "the change is logged with the file it replaced"
change=$(jq -r '.items[0].id' "$changes")
reverted="$work/reverted"
api -X POST "$h2/api/v1/harness/changes/$change/revert" >"$reverted"
check "the owner can revert it" "$reverted" '.[0].change.status == "reverted"'
cmp -s <(printf '%s' "$helper") "$h2_defs/agents/helper.yaml" || fail "the revert didn't put the file back exactly"
ok "and the revert puts the file back exactly"

# The Neo4j store, on a scratch database: what one process stores, another
# finds, and it's still there after a restart.
export NEO4J_PORT=18477
n4="http://127.0.0.1:$NEO4J_PORT"
compose up --detach --wait neo4j
compose up --detach --no-deps neo4j_server
up() {
  for ((try = 1; try <= 60; try++)); do
    curl --silent --fail "$n4/health" >/dev/null 2>&1 && return
    sleep 1
  done
  fail "the server on Neo4j never came up"
}
up
ok "the server starts on the Neo4j store"
graph_stored="$work/graph_stored"
api "$n4/mcp" -d "$(call 1 memory '{"operation":"store","title":"badgers","text":"Honey badgers raid beehives in 2026."}')" >"$graph_stored"
check "it stores a note" "$graph_stored" '.[0].result.structuredContent.result.result == "stored"'
graph_found="$work/graph_found"
{
  hello
  call 1 memory '{"operation":"search","query":"BEEHIVES 2026"}'
} | compose run --rm --no-deps -T neo4j_session >"$graph_found"
check "a second process opens the same graph and finds it" "$graph_found" \
  'map(select(.id==1))[0].result.structuredContent.result.hits[0].text | contains("Honey badgers")'
compose restart neo4j_server >/dev/null
up
graph_kept="$work/graph_kept"
api "$n4/mcp" -d "$(call 1 memory '{"operation":"search","query":"badgers"}')" >"$graph_kept"
check "and it's still there after a restart" "$graph_kept" \
  '.[0].result.structuredContent.result.hits | length == 1'

# Export and import: what the graph holds moves to a new DuckDB store, and
# is found there.
moved="$work/moved"
mkdir -p "$moved"
chmod 777 "$moved"
compose run --rm --no-deps -T -v "$moved:/export" neo4j_session export /export/graph \
  2>"$work/exported" || fail "the export from Neo4j failed" "$work/exported"
grep -q "1 notes" "$work/exported" || fail "the export didn't hold the note" "$work/exported"
ok "the Neo4j store exports"
compose run --rm --no-deps -T -v "$moved:/export" moved_session import /export/graph \
  2>"$work/imported" || fail "the import into DuckDB failed" "$work/imported"
ok "the export imports into a new DuckDB store"
again="$work/again"
compose run --rm --no-deps -T -v "$moved:/export" moved_session import /export/graph \
  2>"$again" && fail "a second import into the same store went through" "$again"
grep -q "isn't empty" "$again" || fail "a second import wasn't refused for the right reason" "$again"
ok "and a second import into it is refused"
moved_found="$work/moved_found"
{
  hello
  call 1 memory '{"operation":"search","query":"beehives"}'
} | compose run --rm --no-deps -T moved_session >"$moved_found"
check "what was stored in the graph is found in the new store" "$moved_found" \
  'map(select(.id==1))[0].result.structuredContent.result.hits[0].text | contains("Honey badgers")'

# The contract: every reply matches the document the server serves.
contract="$work/contract"
scripts/contract_check.sh >"$contract" 2>&1 \
  || fail "a reply doesn't match the document, or a request was handled as it doesn't say" "$contract"
ok "every operation does what the document says, by Schemathesis's fixed requests"

passed=1
echo "The done-test passed."
