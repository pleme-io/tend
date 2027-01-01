use("moji", [:includes])
use("retsu", %i[first is_empty last size take_while])

@doc """
text: The parts as one text.

    text(%w[a b]) #=> "ab"
"""
def text(parts)
  join(parts, "")
end

@doc """
passes: Whether a run's conclusion is green.

    passes("success") #=> true
"""
def passes(conclusion)
  conclusion == "success"
end

@doc """
fails: Whether a run's conclusion is red. A cancelled or skipped run is neither red nor green.

    fails("timed_out") #=> true
    fails("cancelled") #=> false
"""
def fails(conclusion)
  conclusion == "failure" or
    conclusion == "timed_out" or
    conclusion == "startup_failure"
end

@doc """
conclusive: Whether a run says anything of the gate.

    conclusive(["cancelled"]) #=> false
"""
def conclusive(run)
  passes(first(run)) or fails(first(run))
end

@doc """
finding: One instance's state, with the detail and the time it began.
"""
def finding(inst, state, why, since)
  {
    "instance" => inst["name"],
    "state" => state,
    "detail" => why,
    "since" => since
  }
end

@doc """
red_state: A red gate's state by its age: it alerts only past the window.

    red_state(5, 10) #=> "red-within-window"
    red_state(11, 10) #=> "red-past-window"
"""
def red_state(age, window)
  if age > window
    "red-past-window"
  else
    "red-within-window"
  end
end

@doc """
gate_state: The state of a gate from its runs, newest first. Its red begins at the oldest run of the unbroken row of failures.
"""
def gate_state(inst, window, now)
  runs = filter(conclusive, inst["runs"])
  if is_empty(runs)
    finding(inst, "blind", "no finished run on the gate branch", "")
  elsif passes(first(first(runs)))
    finding(inst, "green", "", "")
  else
    oldest = last(take_while((r) -> fails(first(r)), runs))
    finding(inst, red_state(now - oldest[1], window), first(runs)[3], oldest[2])
  end
end

@doc """
command_state: The state of an instance a command already compared with its template.
"""
def command_state(inst)
  if inst["drifted"]
    finding(inst, "drifted", inst["detail"], "")
  else
    finding(inst, "green", "", "")
  end
end

@doc """
instance_state: One instance's state by the source its check reads; an instance that could not be read is blind.
"""
def instance_state(check, inst, now)
  if inst["sight"] == "blind"
    finding(inst, "blind", inst["why"], "")
  elsif check["source"] == "gate"
    gate_state(inst, check["window"], now)
  else
    command_state(inst)
  end
end

@doc """
alerting: Whether a state calls for someone.

    alerting("drifted") #=> true
    alerting("blind") #=> false
"""
def alerting(state)
  state == "drifted" or state == "red-past-window"
end

@doc """
with_state: The findings whose state passes a predicate.

    with_state([{"state" => "blind"}], alerting) #=> []
"""
def with_state(fs, pred)
  filter((f) -> pred(f["state"]), fs)
end

@doc """
blind_rows: What a check could not see: the check itself, the instances it did not reach, and each instance it could not read.
"""
def blind_rows(check, found)
  whole = if check["sight"] == "blind"
    [
      {
        "instance" => check["name"],
        "state" => "blind",
        "detail" => check["why"],
        "since" => ""
      }
    ]
  else
    []
  end
  part = if check["complete"] or check["sight"] == "blind"
    []
  else
    [
      {
        "instance" => "(rest of the check)",
        "state" => "blind",
        "detail" => check["why"],
        "since" => ""
      }
    ]
  end
  append(append(whole, part), with_state(found, (s) -> s == "blind"))
end

@doc """
verdict_of: The word for a check: its first alert, else blind, else red within its window, else green.

    verdict_of([], [1], [1]) #=> "blind"
    verdict_of([], [], []) #=> "green"
"""
def verdict_of(alerts, blind, watch)
  if not is_empty(alerts)
    first(alerts)["state"]
  elsif not is_empty(blind)
    "blind"
  elsif not is_empty(watch)
    "red-within-window"
  else
    "green"
  end
end

@doc """
judge_check: One check judged over its instances. A check turned off says so and holds no finding.
"""
def judge_check(check, now)
  base = {
    "name" => check["name"],
    "kind" => check["kind"],
    "template" => check["template"]
  }
  if check["enabled"] == false
    assoc(
      assoc(assoc(assoc(base, "verdict", "off"), "alerts", []), "blind", []),
      "watch",
      []
    )
  else
    found = map((i) -> instance_state(check, i, now), check["instances"])
    alerts = with_state(found, alerting)
    blind = blind_rows(check, found)
    watch = with_state(found, (s) -> s == "red-within-window")
    green = size(with_state(found, (s) -> s == "green"))
    out = assoc(base, "verdict", verdict_of(alerts, blind, watch))
    assoc(
      assoc(
        assoc(
          assoc(assoc(out, "alerts", alerts), "blind", blind),
          "watch",
          watch
        ),
        "green",
        green
      ),
      "instances",
      size(found)
    )
  end
end

@doc """
group_key: The key of the issue a check belongs to: its kind and its template.

    group_key({"kind" => "ci", "template" => "a/b"}) #=> "ci a/b"
"""
def group_key(r)
  text([r["kind"], " ", r["template"]])
end

@doc """
groups: The checks by the issue they share.

    groups([]) #=> {}
"""
def groups(results)
  reduce(
    fn(acc, r)
      k = group_key(r)
      prior = get(acc, k)
      if prior.nil?
        assoc(acc, k, [r])
      else
        assoc(acc, k, append(prior, [r]))
      end
    end,
    {},
    results
  )
end

@doc """
title_of: The title of a group's issue.

    title_of("ci", "a/b") #=> "drift sentinel: ci instances of a/b"
"""
def title_of(kind, template)
  text(["drift sentinel: ", kind, " instances of ", template])
end

@doc """
row_line: One alert as a table row, with a dash where nobody knows since when.
"""
def row_line(r, a)
  since = if a["since"] == ""
    "-"
  else
    a["since"]
  end
  cells = [r["name"], a["instance"], a["state"], since, a["detail"]]
  text(["| ", join(cells, " | "), " |"])
end

@doc """
alert_lines: Every alert of a group, as table rows.

    alert_lines([]) #=> []
"""
def alert_lines(rs)
  reduce(
    (acc, r) -> append(acc, map((a) -> row_line(r, a), r["alerts"])),
    [],
    rs
  )
end

@doc """
open_body: The text of an open issue: what was found, as a table, and when the issue closes.
"""
def open_body(kind, template, rs)
  head = [
    text(
      [
        "tend's drift sentinel found instances of kind `",
        kind,
        "` that left the template in `",
        template,
        "`, or a gate that stayed red past its window."
      ]
    ),
    "",
    "| Check | Instance | State | Since | Detail |",
    "|---|---|---|---|---|"
  ]
  tail = [
    "",
    "tend updates this issue on each sweep and closes it when every check of this kind is green. A blind check never closes it. The checks are `drift.checks.<name>` in tend's config."
  ]
  join(append(append(head, alert_lines(rs)), tail), line_break)
end

@doc """
close_body: The text an issue is closed with.
"""
def close_body(kind, template)
  text(
    [
      "Every drift check of kind `",
      kind,
      "` for `",
      template,
      "` is green. tend closed this issue."
    ]
  )
end

@doc """
plan_group: What to do with a group's issue: open it on any alert, close it when all is green, and leave it alone when something is blind.
"""
def plan_group(rs)
  r0 = first(rs)
  kind = r0["kind"]
  template = r0["template"]
  base = {
    "kind" => kind,
    "template" => template,
    "title" => title_of(kind, template)
  }
  any_alert = not is_empty(filter((r) -> not is_empty(r["alerts"]), rs))
  all_green = is_empty(filter((r) -> r["verdict"] != "green", rs))
  if any_alert
    assoc(assoc(base, "action", "open"), "body", open_body(kind, template, rs))
  elsif all_green
    assoc(assoc(base, "action", "close"), "body", close_body(kind, template))
  else
    assoc(assoc(base, "action", "hold"), "body", "")
  end
end

@doc """
count_verdict: How many checks hold a verdict.

    count_verdict([{"verdict" => "off"}], "off") #=> 1
"""
def count_verdict(results, v)
  size(filter((r) -> r["verdict"] == v, results))
end

@doc """
overall: The word for the whole sweep: the worst of its checks. One that is off has no say.

    overall([]) #=> "green"
"""
def overall(results)
  live = filter((r) -> r["verdict"] != "off", results)
  if not is_empty(filter((r) -> not is_empty(r["alerts"]), live))
    "alert"
  elsif not is_empty(filter((r) -> not is_empty(r["blind"]), live))
    "blind"
  elsif not is_empty(filter((r) -> not is_empty(r["watch"]), live))
    "watch"
  else
    "green"
  end
end

@doc """
judge: The whole sweep: the verdict, each check, the issue each group needs, and the counts.
"""
def judge(checks, now)
  results = map((c) -> judge_check(c, now), checks)
  {
    "verdict" => overall(results),
    "checks" => results,
    "issues" => map(plan_group, map((e) -> e[1], map_entries(groups(results)))),
    "alerts" => reduce((n, r) -> n + size(r["alerts"]), 0, results),
    "blind" => size(filter((r) -> not is_empty(r["blind"]), results)),
    "off" => count_verdict(results, "off")
  }
end

@doc """
hour: The seconds in an hour.

    hour #=> 3600
"""
def hour()
  3600
end

@doc """
gate: A gate with its runs, for the tests.
"""
def gate(name, runs)
  {
    "name" => name,
    "sight" => "seen",
    "why" => "",
    "drifted" => false,
    "detail" => "",
    "runs" => runs
  }
end

@doc """
tool: An instance a command compared, for the tests.
"""
def tool(name, drifted, detail)
  {
    "name" => name,
    "sight" => "seen",
    "why" => "",
    "drifted" => drifted,
    "detail" => detail,
    "runs" => []
  }
end

@doc """
check: A check that saw all its instances, for the tests.
"""
def check(name, kind, source, instances)
  {
    "name" => name,
    "kind" => kind,
    "template" => text(["pleme-io/", kind]),
    "enabled" => true,
    "window" => 24 * hour,
    "source" => source,
    "sight" => "seen",
    "why" => "",
    "complete" => true,
    "instances" => instances
  }
end

@doc """
run: One run that ended at `at`, for the tests.

    run("success", 5) #=> ["success", 5, "t5", "https://example/5"]
"""
def run(conclusion, at)
  [conclusion, at, text(["t", to_s(at)]), text(["https://example/", to_s(at)])]
end

@doc """
now: The time the tests judge at.

    now #=> 360000
"""
def now()
  100 * hour
end

test "a gate red past its window alerts and names when it went red"
  red = gate(
    "pleme-io/flows",
    [
      run("failure", 90 * hour),
      run("failure", 50 * hour),
      run("success", 40 * hour)
    ]
  )
  out = judge([check("parity", "flows", "gate", [red])], now)
  r = first(out["checks"])
  assert r["verdict"] == "red-past-window"
  assert first(r["alerts"])["since"] == "t180000"
  assert out["verdict"] == "alert"
  assert first(out["issues"])["action"] == "open"
end

test "a gate red within its window is watched, not alerted, and holds the issue"
  red = gate(
    "pleme-io/flows",
    [run("failure", 90 * hour), run("success", 80 * hour)]
  )
  out = judge([check("parity", "flows", "gate", [red])], now)
  r = first(out["checks"])
  assert r["verdict"] == "red-within-window"
  assert is_empty(r["alerts"])
  assert out["verdict"] == "watch"
  assert first(out["issues"])["action"] == "hold"
end

test "cancelled and skipped runs are not evidence either way"
  g = gate(
    "pleme-io/flows",
    [
      run("cancelled", 99 * hour),
      run("success", 98 * hour),
      run("failure", 10 * hour)
    ]
  )
  r = first(judge([check("parity", "flows", "gate", [g])], now)["checks"])
  assert r["verdict"] == "green"
end

test "a gate with no finished run is blind, never green"
  g = gate("pleme-io/flows", [run("cancelled", 99 * hour)])
  out = judge([check("parity", "flows", "gate", [g])], now)
  r = first(out["checks"])
  assert r["verdict"] == "blind"
  assert out["verdict"] == "blind"
  assert first(out["issues"])["action"] == "hold"
end

test "a drifted instance alerts; the clean one is counted green"
  c = check(
    "repo",
    "repo-forge",
    "command",
    [tool("acervo", true, "2 missing"), tool("kensa", false, "")]
  )
  out = judge([c], now)
  r = first(out["checks"])
  assert r["verdict"] == "drifted"
  assert r["green"] == 1
  assert first(r["alerts"])["instance"] == "acervo"
  assert includes(
    first(out["issues"])["body"],
    "| repo | acervo | drifted | - | 2 missing |"
  )
end

test "a check that stopped early reports what it saw and is blind for the rest"
  c = assoc(
    assoc(
      check("repo", "repo-forge", "command", [tool("kensa", false, "")]),
      "complete",
      false
    ),
    "why",
    "render arnes failed"
  )
  r = first(judge([c], now)["checks"])
  assert r["verdict"] == "blind"
  assert first(r["blind"])["detail"] == "render arnes failed"
end

test "a blind check is blind and never closes its issue"
  c = assoc(
    assoc(check("skill", "skills", "command", []), "sight", "blind"),
    "why",
    "skill-lint: not found"
  )
  out = judge([c], now)
  assert first(out["checks"])["verdict"] == "blind"
  assert first(out["issues"])["action"] == "hold"
end

test "an instance that could not be read is blind"
  g = assoc(
    assoc(gate("pleme-io/flows", []), "sight", "blind"),
    "why",
    "rate limited"
  )
  r = first(judge([check("parity", "flows", "gate", [g])], now)["checks"])
  assert r["verdict"] == "blind"
end

test "green on every check of a kind closes its issue"
  g = gate(
    "pleme-io/flows",
    [run("success", 99 * hour), run("failure", 98 * hour)]
  )
  out = judge([check("parity", "flows", "gate", [g])], now)
  assert out["verdict"] == "green"
  assert first(out["issues"])["action"] == "close"
end

test "an off check is off and holds its issue"
  c = assoc(check("parity", "flows", "gate", []), "enabled", false)
  out = judge([c], now)
  assert first(out["checks"])["verdict"] == "off"
  assert out["off"] == 1
  assert out["verdict"] == "green"
  assert first(out["issues"])["action"] == "hold"
end

test "one issue per kind and template, however many checks feed it"
  a = check(
    "parity-a",
    "flows",
    "gate",
    [gate("x", [run("failure", 1 * hour)])]
  )
  b = check(
    "parity-b",
    "flows",
    "gate",
    [gate("y", [run("failure", 2 * hour)])]
  )
  out = judge([a, b], now)
  assert size(out["issues"]) == 1
  assert out["alerts"] == 2
end
