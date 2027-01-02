@moduledoc """
sprawl: the judgement over every branch, stash, worktree and backup ref tend reads from a workspace. Report only: a verdict and a command as text, and nothing here changes a ref.

Each rule is a kousei entry, on, tuned, off or refused alone. The first standing rule that holds for an item names its verdict; a repo tend could not read is blind, never zero.

    verdict_of(judge([item("branch", {"ahead" => 0})], rules_of([]), ctx_fixture)[0]) #=> "landed"
"""

use("junjo", [:sort_stable_by])

use(
  "kousei",
  %i[
    entry
    field
    flag
    int_in
    kind_of
    list_of
    name_of
    one_of
    overlay
    required
    text
    value_of
  ]
)

use("moji", %i[glob_match? includes])

use("retsu", %i[contains find_first first flat_map is_empty size take_n])

use("shuugou", %i[group_by unique])

@doc """
severities: How loud a rule may be, loudest first.

    first(severities) #=> "alert"
"""
def severities()
  %w[alert warn info]
end

@doc """
kinds: What a rule may judge.

    contains(kinds, "stash") #=> true
"""
def kinds()
  %w[branch remote-branch stash worktree backup-ref default-branch clone]
end

@doc """
ops: How a rule's clause compares an item's field with its value. A number nobody could read passes no comparison.
"""
def ops()
  {
    "eq" => (a, b) -> a == b,
    "ne" => (a, b) -> a != b,
    "lt" => (a, b) -> number?(a) and a < b,
    "le" => (a, b) -> number?(a) and a <= b,
    "gt" => (a, b) -> number?(a) and a > b,
    "ge" => (a, b) -> number?(a) and a >= b,
    "glob" => (a, b) -> string?(a) and glob_match?(b, a),
    "contains_any" => (a, b) -> string?(a) and any?((s) -> includes(a, s), b)
  }
end

@doc """
holds?: One clause over an item: `[field, op, value]`. An unknown field holds for nothing but the op "unknown", so a count never read cannot satisfy a rule. A clause is always three long: a list of two-string lists reads as a map when it crosses JSON.

    holds?({"unique" => 0}, ["unique", "eq", 0]) #=> true
    holds?({}, ["unique", "eq", 0]) #=> false
    holds?({}, ["unique", "unknown", true]) #=> true
"""
def holds?(item, clause)
  v = get(item, clause[0])
  if clause[1] == "unknown"
    v.nil?
  elsif v.nil?
    false
  else
    get(ops, clause[1])(v, clause[2])
  end
end

@doc """
any_glob?: Whether a text matches one of the globs. A field that is not text matches none.

    any_glob?(["a*"], "abc") #=> true
    any_glob?(["a*"], nil) #=> false
"""
def any_glob?(globs, v)
  string?(v) and any?((g) -> glob_match?(g, v), globs)
end

@doc """
within_scope?: Whether an item is inside a rule's scope. A bound the scope leaves out holds for all, and an unknown age is inside no age bound.

    within_scope?({"org" => "a"}, {"org" => ["b"]}) #=> false
    within_scope?({"age_hours" => nil}, {"min_age_hours" => 1}) #=> false
"""
def within_scope?(item, scope)
  list_ok = fn(key, field)
    get(scope, key).nil? or any_glob?(get(scope, key), get(item, field))
  end
  age = item["age_hours"]
  list_ok("org", "org") and
    list_ok("repo", "repo") and
    list_ok("ref", "ref") and
    list_ok("author", "author") and
    (
      scope["min_age_hours"].nil? or
      number?(age) and age >= scope["min_age_hours"]
    ) and
    (
      scope["max_age_hours"].nil? or
      number?(age) and age < scope["max_age_hours"]
    )
end

@doc """
rule_holds?: Whether a rule judges an item: its kind, its scope and every clause hold.
"""
def rule_holds?(item, rule)
  contains(rule["kinds"], item["kind"]) and
    within_scope?(item, rule["scope"] or {}) and
    every?((c) -> holds?(item, c), rule["when"] or [])
end

@doc """
landed: true when nothing on the ref is new to the base, false when something is, nil when a count was not read. A merge commit carries work the patch comparison does not see, so a branch of merges alone is not landed by it.

    landed({"ahead" => 0}) #=> true
    landed({"ahead" => 3, "unique" => 0, "merges" => 0}) #=> true
    landed({"ahead" => 3, "unique" => 0, "merges" => 1}) #=> false
    landed({"ahead" => 3, "diff_empty" => true}) #=> true
    landed({"ahead" => 3}) #=> nil
    landed({}) #=> nil
"""
def landed(item)
  ahead = item["ahead"]
  unique = item["unique"]
  merges = item["merges"]
  empty = item["diff_empty"]
  if ahead == 0 or empty == true
    if ahead.nil? and empty != true
      nil
    else
      true
    end
  elsif ahead.nil? or unique.nil? or merges.nil?
    nil
  else
    unique == 0 and merges == 0
  end
end

@doc """
carries_author?: Whether an item's kind has an author to read.

    carries_author?({"kind" => "stash"}) #=> false
"""
def carries_author?(item)
  contains(%w[branch remote-branch backup-ref default-branch], item["kind"])
end

@doc """
own?: Whether the operator wrote it. A stash or a worktree is local to this machine, so it is the operator's. A branch with no author read is not.

    own?({"kind" => "branch", "author" => "a"}, ["a"]) #=> true
    own?({"kind" => "branch", "author" => "b", "email" => "a"}, ["a"]) #=> true
    own?({"kind" => "branch", "author" => "b"}, ["a"]) #=> false
    own?({"kind" => "branch"}, ["a"]) #=> false
    own?({"kind" => "stash"}, []) #=> true
"""
def own?(item, own)
  if carries_author?(item)
    contains(own, item["author"]) or contains(own, item["email"])
  else
    true
  end
end

@doc """
enriched: An item with what the rules ask of it: its age, whether it landed, whose it is, and why it is only reported.
"""
def enriched(item, ctx)
  committed = item["committed_unix"]
  age = if committed.nil?
    item["age_hours"]
  else
    floor((ctx["now"] - committed) / 3600)
  end
  own = own?(item, ctx["own"])
  fetched = item["fetched_unix"]
  org = item["org"]
  protected = contains(ctx["report_only_orgs"], org)
  why = if protected
    "#{org} is report-only"
  elsif not own
    "#{item["kind"]} by #{item["author"] or "an unread author"}"
  else
    ""
  end
  overlay(
    item,
    {
      "age_hours" => age,
      "fetched_hours" => if fetched.nil?
        item["fetched_hours"]
      else
        floor((ctx["now"] - fetched) / 3600)
      end,
      "landed" => landed(item),
      "own" => own,
      "report_only" => protected or not own,
      "report_why" => why
    }
  )
end

@doc """
fill: A template with an item's fields in their places.

    fill("git -C {path} log {ref}", {"path" => "/p", "ref" => "x"}) #=> "git -C /p log x"
"""
def fill(template, item)
  reduce(
    (text, key) -> replace(text, "{#{key}}", to_s(get(item, key))),
    template,
    %w[path repo ref branch base author]
  )
end

@doc """
look: The command that only looks at an item, for one that is not ours to change.

    look({"kind" => "worktree", "path" => "/p"}) #=> "git -C /p worktree list"
"""
def look(item)
  kind = item["kind"]
  template = if kind == "stash"
    "git -C {path} stash show {ref}"
  elsif kind == "worktree"
    "git -C {path} worktree list"
  else
    "git -C {path} log --oneline -5 {ref}"
  end
  fill(template, item)
end

@doc """
next_of: The command a rule suggests. A protected item gets a read-only look whatever the rule says, so no operator rule can suggest deleting it.

    next_of({"report_only" => false, "ref" => "x"}, {"next" => "drop {ref}"}) #=> "drop x"
    next_of({"report_only" => false}, {}) #=> ""
"""
def next_of(item, rule)
  if item["report_only"]
    "report only (#{item["report_why"]}): #{look(item)}"
  else
    fill(rule["next"] or "", item)
  end
end

@doc """
scope_table: The bounds a scope may set.
"""
def scope_table()
  globs = list_of(text)
  [
    field("org", globs),
    field("repo", globs),
    field("ref", globs),
    field("author", globs),
    field("min_age_hours", int_in(0, 1_000_000)),
    field("max_age_hours", int_in(0, 1_000_000))
  ]
end

@doc """
clause_why: Why a clause is refused, or nil when it stands.

    clause_why(["age_hours", "ge", 2]) #=> nil
    clause_why(["ahead", "ge"]) != nil #=> true
"""
def clause_why(c)
  if not list?(c) or length(c) < 2
    "#{c} is not [field, op, value]"
  elsif c[1] == "unknown"
    nil
  elsif get(ops, c[1]).nil?
    "#{c[1]} is not an op: #{join(map(first, map_entries(ops)), ", ")}, unknown"
  elsif length(c) != 3
    "#{c} is not [field, op, value]"
  end
end

@doc """
scope_why: Why a scope is refused, or nil when it stands.
"""
def scope_why(v)
  first(kousei::record_whys(scope_table, v))
end

@doc """
example_why: Why an example is refused, or nil when it stands.

    example_why({"item" => {}, "expect" => "active"}) #=> nil
"""
def example_why(e)
  if not map?(e) or e["item"].nil? or e["expect"].nil?
    "#{e} is not {item:, expect:}"
  end
end

@doc """
some_examples: A check that a list holds at least one example and that each one stands.

    some_examples(example_why)([]) #=> "a rule carries at least one example"
"""
def some_examples(check)
  fn(v)
    if not list?(v) or is_empty(v)
      "a rule carries at least one example"
    else
      list_of(check)(v)
    end
  end
end

@doc """
schema: What a rule may say, field by field.
"""
def schema()
  {
    rule: [
      required(field("verdict", text)),
      required(field("kinds", list_of(one_of(kinds)))),
      field("when", list_of(clause_why)),
      field("scope", scope_why),
      required(field("severity", one_of(severities))),
      field("next", text),
      field("announce", flag),
      required(field("examples", some_examples(example_why)))
    ]
  }
end

@doc """
stringed: A value with text for every map key, as JSON hands one over.

    stringed({a: [{b: 1}]}) #=> {"a" => [{"b" => 1}]}
"""
def stringed(v)
  if map?(v)
    reduce(
      (acc, p) -> assoc(acc, to_s(p[0]), stringed(p[1])),
      {},
      map_entries(v)
    )
  elsif list?(v) and not string?(v)
    map(stringed, v)
  else
    v
  end
end

@doc """
rule: A rule entry with its fields keyed by text.
"""
def rule(name, fields)
  entry(:rule, name, stringed(fields))
end

@doc """
example: An item and the verdict it must get.

    example({kind: "stash"}, "x")[:expect] #=> "x"
"""
def example(item, expect)
  {item:, expect:}
end

@doc """
kept_refs: The branches a program moves and others follow, and those of a land that runs: deleting one breaks who follows it (theory ONLY-MAIN.md).

    member?("origin/promoted", kept_refs) #=> true
"""
def kept_refs()
  flat_map(
    %w[v? v?? promoted land-queue/* land-verdict/* land/*],
    (name) -> [name, "origin/#{name}"]
  )
end

@doc """
branch_kinds: The kinds that are branches, here and on the remote.

    branch_kinds #=> ["branch", "remote-branch"]
"""
def branch_kinds()
  %w[branch remote-branch]
end

@doc """
open_branch_default: The integration loop's default: an own branch not landed on its base alerts once it is 48 hours old.

    open_branch_default["max_age_hours"] #=> 48
"""
def open_branch_default()
  {"enabled" => true, "max_age_hours" => 48}
end

@doc """
young_hours: How long a branch reads as active. With the open-branch alert on it is the alert's age, so a branch is active or overdue and never between; off, it is the 72 hours tend used before the alert.

    young_hours({"enabled" => true, "max_age_hours" => 48}) #=> 48
    young_hours({"enabled" => false, "max_age_hours" => 48}) #=> 72
"""
def young_hours(open)
  if open["enabled"]
    open["max_age_hours"]
  else
    72
  end
end

@doc """
checked_out_scope: A checked-out branch is quiet only while it is young. With the open-branch alert on, a worktree's branch past the alert's age is judged like any other, so a worktree cannot hide an overdue branch.

    checked_out_scope({"enabled" => true, "max_age_hours" => 48}) #=> {max_age_hours: 48}
    checked_out_scope({"enabled" => false, "max_age_hours" => 48}) #=> {}
"""
def checked_out_scope(open)
  if open["enabled"]
    {max_age_hours: open["max_age_hours"]}
  else
    {}
  end
end

@doc """
unlanded: The verdict an old branch with work in it gets, by whether the overdue rule is on.

    unlanded({"enabled" => false}) #=> "lingering"
"""
def unlanded(open)
  if open["enabled"]
    "overdue-branch"
  else
    "lingering"
  end
end

@doc """
active_examples: The examples at the edge where a branch stops being young.
"""
def active_examples(open)
  hours = young_hours(open)
  older = example({kind: "branch", age_hours: hours, ahead: 4}, unlanded(open))
  if hours > 0
    [example({kind: "branch", age_hours: hours - 1, ahead: 4}, "active"), older]
  else
    [older]
  end
end

@doc """
builtin: The rules tend ships with, in the order they are asked.
"""
def builtin(open)
  after = unlanded(open)
  [
    rule(
      "default-branch-diverged",
      {
        verdict: "default-branch-diverged",
        kinds: ["default-branch"],
        when: [["no_merge_base", "eq", true]],
        severity: "alert",
        next: "git -C {path} log --oneline --left-right {branch}...{base}",
        examples: [
          example(
            {kind: "default-branch", no_merge_base: true},
            "default-branch-diverged"
          ),
          example({kind: "default-branch"}, "unclassified")
        ]
      }
    ),
    rule(
      "stale-fetch",
      {
        verdict: "stale-fetch",
        kinds: ["clone"],
        when: [["fetched_hours", "ge", 6]],
        severity: "alert",
        next: "git -C {path} fetch origin; tend daemon logs name why the pull skipped it",
        examples: [
          example({kind: "clone", fetched_hours: 6}, "stale-fetch"),
          example({kind: "clone", fetched_hours: 5}, "catching-up")
        ]
      }
    ),
    rule(
      "behind-upstream",
      {
        verdict: "behind-upstream",
        kinds: ["clone"],
        when: [["behind", "gt", 0], ["age_hours", "ge", 2]],
        severity: "alert",
        next: "git -C {path} status; commit or drop what blocks git -C {path} merge --ff-only @{u}",
        examples: [
          example({kind: "clone", behind: 3, age_hours: 2}, "behind-upstream"),
          example({kind: "clone", behind: 3, age_hours: 1}, "catching-up")
        ]
      }
    ),
    rule(
      "catching-up",
      {
        verdict: "catching-up",
        kinds: ["clone"],
        when: [],
        severity: "info",
        next: "tend pulls it on its next pass",
        examples: [example({kind: "clone"}, "catching-up")]
      }
    ),
    rule(
      "dead-worktree",
      {
        verdict: "dead-worktree",
        kinds: ["worktree"],
        when: [["exists", "eq", false]],
        severity: "warn",
        next: "git -C {path} worktree prune",
        examples: [
          example({kind: "worktree", exists: false}, "dead-worktree"),
          example({kind: "worktree"}, "idle-worktree")
        ]
      }
    ),
    rule(
      "dirty-worktree",
      {
        verdict: "dirty-worktree",
        kinds: ["worktree"],
        when: [["dirty", "eq", true]],
        severity: "warn",
        next: "git -C {ref} status --short",
        examples: [
          example(
            {kind: "worktree", exists: true, dirty: true},
            "dirty-worktree"
          )
        ]
      }
    ),
    rule(
      "idle-worktree",
      {
        verdict: "idle-worktree",
        kinds: ["worktree"],
        severity: "info",
        next: "git -C {path} worktree remove {ref}",
        examples: [
          example(
            {kind: "worktree", exists: true, dirty: false},
            "idle-worktree"
          )
        ]
      }
    ),
    rule(
      "bulk-sweep-stash",
      {
        verdict: "bulk-sweep-stash",
        kinds: ["stash"],
        when: [
          [
            "message",
            "contains_any",
            %w[retire-spec-autostash- claude-fleet-clean-]
          ]
        ],
        severity: "info",
        next: "git -C {path} stash show {ref}",
        examples: [
          example(
            {
              kind: "stash",
              message: "On main: retire-spec-autostash-2026-10-01"
            },
            "bulk-sweep-stash"
          ),
          example(
            {kind: "stash", message: "On main: claude-fleet-clean-9"},
            "bulk-sweep-stash"
          ),
          example(
            {kind: "stash", message: "On main: my work"},
            "individual-stash"
          )
        ]
      }
    ),
    rule(
      "individual-stash",
      {
        verdict: "individual-stash",
        kinds: ["stash"],
        severity: "warn",
        next: "git -C {path} stash show -p {ref}",
        examples: [
          example({kind: "stash", message: "WIP on main"}, "individual-stash")
        ]
      }
    ),
    rule(
      "backup-ref",
      {
        verdict: "backup-ref",
        kinds: ["backup-ref"],
        severity: "info",
        next: "git -C {path} log --oneline -3 {ref}",
        examples: [
          example(
            {
              kind: "backup-ref",
              ref: "refs/backup/closed-2026-11-03/x",
              author: "someone"
            },
            "backup-ref"
          )
        ]
      }
    ),
    rule(
      "kept-branch",
      {
        verdict: "kept-branch",
        kinds: branch_kinds,
        scope: {ref: kept_refs},
        when: [["landed", "eq", true]],
        severity: "info",
        announce: false,
        next: "git -C {path} log --oneline -3 {ref}",
        examples: [
          example(
            {kind: "remote-branch", ref: "origin/v1", landed: true, ahead: 0},
            "kept-branch"
          ),
          example(
            {
              kind: "remote-branch",
              ref: "origin/promoted",
              landed: true,
              ahead: 0
            },
            "kept-branch"
          ),
          example(
            {kind: "branch", ref: "land-queue/x", landed: true, ahead: 0},
            "kept-branch"
          )
        ]
      }
    ),
    rule(
      "foreign-author",
      {
        verdict: "foreign-author",
        kinds: branch_kinds,
        when: [["own", "eq", false]],
        severity: "info",
        examples: [
          example(
            {kind: "branch", author: "someone", ahead: 0},
            "foreign-author"
          ),
          example({kind: "remote-branch", author: "someone"}, "foreign-author")
        ]
      }
    ),
    rule(
      "checked-out",
      {
        verdict: "checked-out",
        kinds: ["branch"],
        when: [["checked_out", "eq", true]],
        scope: checked_out_scope(open),
        severity: "info",
        announce: false,
        examples: [
          example(
            {kind: "branch", checked_out: true, age_hours: 0, ahead: 0},
            "checked-out"
          ),
          example(
            {kind: "remote-branch", checked_out: true, ahead: 0},
            "landed"
          )
        ]
      }
    ),
    rule(
      "active",
      {
        verdict: "active",
        kinds: branch_kinds,
        scope: {max_age_hours: young_hours(open)},
        severity: "info",
        announce: false,
        examples: active_examples(open)
      }
    ),
    rule(
      "landed",
      {
        verdict: "landed",
        kinds: ["branch"],
        when: [["landed", "eq", true]],
        severity: "warn",
        next: "git -C {path} branch -D {branch}",
        examples: [
          example({kind: "branch", ahead: 0}, "landed"),
          example({kind: "branch", ahead: 5, unique: 0, merges: 0}, "landed"),
          example({kind: "branch", ahead: 5, unique: 2, merges: 0}, after),
          example({kind: "branch", ahead: 5}, after)
        ]
      }
    ),
    rule(
      "landed-remote",
      {
        verdict: "landed",
        kinds: ["remote-branch"],
        when: [["landed", "eq", true]],
        severity: "warn",
        next: "git -C {path} push origin --delete {branch}",
        examples: [
          example({kind: "remote-branch", ahead: 5, diff_empty: true}, "landed")
        ]
      }
    ),
    rule(
      "overdue-branch",
      {
        verdict: "overdue-branch",
        kinds: branch_kinds,
        when: [["report_only", "eq", false]],
        scope: {min_age_hours: open["max_age_hours"]},
        severity: "alert",
        next: "git -C {path} log --oneline {base}..{ref}",
        examples: [
          example(
            {kind: "branch", age_hours: open["max_age_hours"], ahead: 3},
            "overdue-branch"
          ),
          example(
            {kind: "remote-branch", age_hours: open["max_age_hours"] + 24},
            "overdue-branch"
          ),
          example(
            {kind: "branch", age_hours: open["max_age_hours"], ahead: 0},
            "landed"
          ),
          example(
            {
              kind: "branch",
              org: "akeylesslabs",
              age_hours: open["max_age_hours"],
              ahead: 3
            },
            "lingering"
          )
        ]
      }
    ),
    rule(
      "lingering",
      {
        verdict: "lingering",
        kinds: branch_kinds,
        severity: "warn",
        next: "git -C {path} log --oneline {base}..{ref}",
        examples: [
          example(
            {kind: "branch", age_hours: nil, ahead: 56, unique: 56, merges: 0},
            "lingering"
          ),
          example({kind: "remote-branch", age_hours: nil}, "lingering")
        ]
      }
    )
  ]
end

@doc """
lifted: An entry of the config as a kousei entry. What is not a map is handed on for the judge to refuse.

    lifted(3) #=> 3
"""
def lifted(e)
  if not map?(e)
    e
  else
    value = stringed(e["value"] or e[:value] or {})
    kind = to_s(e["entry"] or e[:entry])
    name = e["name"] or e[:name]
    target = :rule
    if kind == "rule"
      rule(name, value)
    elsif kind == "off"
      kousei::off(target, name)
    elsif kind == "tune"
      kousei::tune(target, name, value["fields"] or {})
    else
      entry(kind, name, value)
    end
  end
end

@doc """
plain?: Whether an entry declares a rule of its own.

    plain?(3) #=> false
"""
def plain?(e)
  map?(e) and kind_of(e) == :rule
end

@doc """
open_off: The entry that turns the overdue rule off.

    open_off["name"] #=> "overdue-branch"
"""
def open_off()
  {
    "entry" => "off",
    "name" => "overdue-branch",
    "value" => {"target" => "rule"}
  }
end

@doc """
rules_of: The operator's entries over the built-in rules, judged, with the open-branch alert at its default.

    size(rules_of([])[:rules]) > 0 #=> true
    rules_of([])[:refusals] #=> []
"""
def rules_of(entries)
  rules_with(entries, open_branch_default)
end

@doc """
rules_with: The operator's entries over the built-in rules, judged. An operator rule goes first and a rule named like a built-in replaces it; off and tune reach both. Each bad entry is refused alone. `open` is `sprawl.open_branch`: off, the overdue-branch rule is configured off and the branch falls through to lingering.

    rules_with([], {"enabled" => false, "max_age_hours" => 48})[:off] #=> ["overdue-branch"]
"""
def rules_with(entries, open)
  wanted = if open["enabled"]
    entries
  else
    append(entries, [open_off])
  end
  lifts = map(lifted, wanted)
  named = map(name_of, filter(plain?, lifts))
  kept = filter((e) -> not contains(named, name_of(e)), builtin(open))
  judged = kousei::judge(
    schema,
    append(filter(plain?, lifts), kept, filter((e) -> not plain?(e), lifts))
  )
  {
    rules: map(
      (e) -> assoc(value_of(e), "name", name_of(e)),
      judged[:accepted]
    ),
    off: map(name_of, judged[:off]),
    refusals: map((r) -> "#{r[1]}", judged[:refusals])
  }
end

@doc """
wire_rules: The rules in force as the daemon takes them, without their examples, with what is off and what was refused.
"""
def wire_rules(entries, open)
  out = rules_with(entries, open)
  {
    "rules" => map((r) -> assoc(r, "examples", []), out[:rules]),
    "off" => out[:off],
    "refusals" => out[:refusals]
  }
end

@doc """
rank: A severity's place in the order, loudest first.

    rank("alert") #=> 0
    rank("info") #=> 2
"""
def rank(severity)
  if severity == "alert"
    0
  elsif severity == "warn"
    1
  else
    2
  end
end

@doc """
unclassified: The rule for an item no rule judges. It warns, since a gap in the rules is a finding.

    unclassified["severity"] #=> "warn"
"""
def unclassified()
  {"name" => "unclassified", "verdict" => "unclassified", "severity" => "warn"}
end

@doc """
classified: The first rule that judges an item.

    classified({"kind" => "x"}, [])["verdict"] #=> "unclassified"
"""
def classified(item, rules)
  find_first((r) -> rule_holds?(item, r), rules) or unclassified
end

@doc """
judged_row: One item judged, as the row the daemon reads.
"""
def judged_row(raw, rules, ctx)
  item = enriched(raw, ctx)
  rule = classified(item, rules)
  [
    rule["verdict"],
    rule["name"],
    rule["severity"],
    next_of(item, rule),
    item["report_only"],
    rank(rule["severity"]),
    rule["announce"] != false,
    item["age_hours"],
    item["landed"]
  ]
end

@doc """
judge_items: One row per item, in order: verdict, rule, severity, next command, report-only, severity rank, announce, age in hours, landed.
"""
def judge_items(items, rules, ctx)
  map((i) -> judged_row(i, rules, ctx), items)
end

@doc """
verdict_of: The verdict in a judged row.

    verdict_of(["landed", "r", "warn"]) #=> "landed"
"""
def verdict_of(row)
  first(row)
end

@doc """
severity_of: The severity in a judged row.

    severity_of(["landed", "r", "warn"]) #=> "warn"
"""
def severity_of(row)
  row[2]
end

@doc """
judge: Every item judged under the rules in force.

    judge([], {rules: []}, {}) #=> []
"""
def judge(items, standing, ctx)
  judge_items(items, standing[:rules], ctx)
end

@doc """
class_row: One verdict's row of the summary: how many items hold it, in how many repos.
"""
def class_row(group)
  rows = group[1]
  {
    "verdict" => group[0],
    "severity" => first(rows)[1],
    "rank" => first(rows)[2],
    "announce" => first(rows)[3],
    "count" => size(rows),
    "repos" => size(unique(map((r) -> r[4], rows)))
  }
end

@doc """
classes: Per verdict the count and the repos that hold it, worst severity first, then largest. Each row is `[verdict, severity, rank, announce, repo]`.

    classes([]) #=> []
"""
def classes(rows)
  grouped = group_by(rows, first)
  counted = map(class_row, grouped)
  sort_stable_by((c) -> c["rank"] * 1_000_000 - c["count"], counted)
end

@doc """
plural: A count with its word.

    plural(1, "repo") #=> "1 repo"
    plural(2, "repo") #=> "2 repos"
"""
def plural(n, word)
  if n == 1
    "#{n} #{word}"
  else
    "#{n} #{word}s"
  end
end

@doc """
class_line: A summary row as its sentence, with the command that lists the items.
"""
def class_line(c)
  "tend sprawl: #{c["count"]} #{c["verdict"]} in #{plural(c["repos"], "repo")} (#{c["severity"]}); tend sprawl --verdict #{c["verdict"]}."
end

@doc """
age_words: Seconds in the largest unit that fits.

    age_words(59) #=> "59s"
    age_words(7200) #=> "2h"
"""
def age_words(secs)
  if secs < 60
    "#{secs}s"
  elsif secs < 3600
    "#{floor(secs / 60)}m"
  elsif secs < 86400
    "#{floor(secs / 3600)}h"
  else
    "#{floor(secs / 86400)}d"
  end
end

@doc """
stale_line: The sentence that says the counts come from an old snapshot, and why.
"""
def stale_line(meta)
  "tend sprawl: the snapshot is #{age_words(meta["age_secs"])} old, so these counts may be behind. #{meta["why"]}"
end

@doc """
blind_line: The sentence that says some repos were not read, so no one takes them for clean.
"""
def blind_line(meta)
  "tend sprawl: #{plural(meta["blind"], "repo")} blind of #{meta["total"]}: unread, not zero; tend sprawl --json lists them."
end

@doc """
session_lines: One line per class with a count, never per branch. A stale or partly read snapshot says so, and no snapshot is blind.

    session_lines([], {"snapshot" => false, "why" => "no scan yet."}) #=> ["tend sprawl: no snapshot, so branch and stash sprawl is unseen (blind). no scan yet."]
    session_lines([], {"snapshot" => true, "stale" => false, "blind" => 0, "total" => 2, "age_secs" => 1}) #=> []
"""
def session_lines(classes, meta)
  if not meta["snapshot"]
    [
      "tend sprawl: no snapshot, so branch and stash sprawl is unseen (blind). #{meta["why"]}"
    ]
  else
    head = if meta["stale"]
      [stale_line(meta)]
    else
      []
    end
    blind = if meta["blind"] > 0
      [blind_line(meta)]
    else
      []
    end
    shown = filter((c) -> c["announce"], classes)
    append(head, map(class_line, shown), blind)
  end
end

@doc """
hours_words: Hours, in days from two days on.

    hours_words(47) #=> "47h"
    hours_words(48) #=> "2d"
"""
def hours_words(h)
  if h < 48
    "#{h}h"
  else
    "#{floor(h / 24)}d"
  end
end

@doc """
alert_line: One branch that needs someone, across its local and remote copies: its greatest age, whether it is pushed, and the ways to settle it.
"""
def alert_line(group)
  rows = group[1]
  head = first(rows)
  age = reduce(
    fn(acc, r)
      if r[3] > acc
        r[3]
      else
        acc
      end
    end,
    0,
    rows
  )
  held = if any?((r) -> r[4] == true, rows)
    "pushed"
  elsif any?((r) -> r[4].nil?, rows)
    "push unread"
  else
    "local only"
  end
  "tend sprawl: 🔴 #{head[0]} #{head[1]} #{head[2]}, #{hours_words(age)} old, #{held}; land it, rebase it, or archive it to refs/archive/#{head[2]} and delete it."
end

@doc """
alert_lines: One line per branch an alert names, with its repo, age and whether origin holds it; a local branch and its origin copy are one line. At most `cap` lines, then one that counts the rest. Each row is `[verdict, repo, branch, age_hours, pushed]`.

    alert_lines([["overdue-branch", "pleme-io/tend", "wip/x", 50, false]], 5) #=> ["tend sprawl: 🔴 overdue-branch pleme-io/tend wip/x, 2d old, local only; land it, rebase it, or archive it to refs/archive/wip/x and delete it."]
    alert_lines([], 5) #=> []
"""
def alert_lines(rows, cap)
  groups = group_by(rows, (r) -> "#{r[0]} #{r[1]} #{r[2]}")
  shown = map(alert_line, take_n(groups, cap))
  rest = size(groups) - size(shown)
  if rest > 0
    append(
      shown,
      [
        "tend sprawl: 🔴 #{rest} more open branches past their age; tend sprawl --verdict overdue-branch."
      ]
    )
  else
    shown
  end
end

@doc """
status_mark: The mark for a branch: the severity decides, and a quiet one is a tick only while active.

    status_mark(["active", 2]) #=> "✅"
    status_mark(["landed", 1]) #=> "⚠️"
"""
def status_mark(row)
  if row[1] == 0
    "❌"
  elsif row[1] == 1
    "⚠️"
  elsif row[0] == "active"
    "✅"
  else
    "➖"
  end
end

@doc """
verdict_words: A verdict as a person reads it.

    verdict_words("landed") #=> "landed, not deleted"
"""
def verdict_words(verdict)
  if verdict == "landed"
    "landed, not deleted"
  else
    verdict
  end
end

@doc """
branch_line: One branch in a repo's list: its age, whether it is pushed, its state and where it is checked out.
"""
def branch_line(row)
  held = if row[5] == true
    "pushed"
  elsif row[5].nil?
    "push unread"
  else
    "local only"
  end
  place = if row[7] == ""
    ""
  else
    ", checked out at #{row[7]}"
  end
  "    #{status_mark(row)} #{row[3]}: #{hours_words(row[4])} old, #{held}, #{row[6]}, #{verdict_words(row[0])}#{place}"
end

@doc """
oldest_first: The rows from the oldest to the youngest; ties keep their order.
"""
def oldest_first(rows)
  sort_stable_by((r) -> -r[4], rows)
end

@doc """
branch_lines: `tend status`'s view of the sprawl judgement: every own non-default branch, local and on origin, per repo, oldest first, each with its age, whether origin holds it, merged, patch-applied or open, its worktree, and its verdict. `problems` keeps the alert and warn rows. Each row is `[verdict, rank, repo, ref, age_hours, pushed, merge, worktree]`.

    branch_lines([], false) #=> ["branches: none open"]
    branch_lines([["overdue-branch", 0, "pleme-io/tend", "wip/x", 50, false, "open", ""]], true) #=> ["branches: 1 in 1 repo, oldest first (1 overdue-branch)", "  pleme-io/tend", "    ❌ wip/x: 2d old, local only, open, overdue-branch"]
"""
def branch_lines(rows, problems)
  kept = oldest_first(filter((r) -> not problems or r[1] <= 1, rows))
  if is_empty(kept)
    if problems
      ["branches: none need attention"]
    else
      ["branches: none open"]
    end
  else
    repos = unique(map((r) -> r[2], kept))
    counts = map(
      (v) -> "#{size(filter((r) -> r[0] == v, kept))} #{v}",
      unique(map((r) -> r[0], sort_stable_by((r) -> r[1], kept)))
    )
    head = "branches: #{size(kept)} in #{plural(size(repos), "repo")}, oldest first (#{join(counts, ", ")})"
    append(
      [head],
      flat_map(
        repos,
        fn(repo)
          append(
            ["  #{repo}"],
            map(branch_line, filter((r) -> r[2] == repo, kept))
          )
        end
      )
    )
  end
end

test "the status view lists each branch per repo, oldest first, and problems keeps alert and warn"
  rows = [
    ["active", 2, "pleme-io/a", "young", 3, true, "open", ""],
    ["overdue-branch", 0, "pleme-io/b", "old", 90, false, "open", ""],
    ["landed", 1, "pleme-io/a", "origin/done", 200, true, "merged", ""],
    ["checked-out", 2, "pleme-io/a", "wt", 5, false, "open", "/w/a-wt"]
  ]
  lines = branch_lines(rows, false)
  assert first(lines) ==
    "branches: 4 in 2 repos, oldest first (1 overdue-branch, 1 landed, 1 checked-out, 1 active)"
  assert lines[1] == "  pleme-io/a"
  assert lines[2] ==
    "    ⚠️ origin/done: 8d old, pushed, merged, landed, not deleted"
  assert lines[3] ==
    "    ➖ wt: 5h old, local only, open, checked-out, checked out at /w/a-wt"
  assert lines[4] == "    ✅ young: 3h old, pushed, open, active"
  assert lines[5] == "  pleme-io/b"
  assert lines[6] == "    ❌ old: 3d old, local only, open, overdue-branch"
  unread = branch_lines(
    [["lingering", 1, "pleme-io/c", "x", 60, nil, "unread", ""]],
    false
  )
  assert unread[2] == "    ⚠️ x: 2d old, push unread, unread, lingering"
  quiet = branch_lines(rows, true)
  assert size(quiet) == 5
  assert not any?((l) -> includes(l, "young"), quiet)
end

test "a worktree hides a branch only while it is young"
  on = {"enabled" => true, "max_age_hours" => 48}
  off = {"enabled" => false, "max_age_hours" => 48}
  old = {"checked_out" => true, "age_hours" => 90, "ahead" => 2}
  assert with_open("branch", old, on) == "overdue-branch"
  assert with_open("branch", old, off) == "checked-out"
  assert with_open(
    "branch",
    {"checked_out" => true, "age_hours" => 2, "ahead" => 2},
    on
  ) == "checked-out"
end

@doc """
status_line: The one line `tend status` prints.

    status_line([], {"snapshot" => false}) #=> "sprawl: blind (no snapshot; tend sprawl refresh)"
"""
def status_line(classes, meta)
  if not meta["snapshot"]
    "sprawl: blind (no snapshot; tend sprawl refresh)"
  else
    counted = fn(rank)
      reduce(
        fn(acc, c)
          if c["rank"] == rank
            acc + c["count"]
          else
            acc
          end
        end,
        0,
        classes
      )
    end
    state = if meta["stale"]
      "stale, "
    else
      ""
    end
    "sprawl: #{counted(0)} alert, #{counted(1)} warn, #{counted(2)} info; #{meta["read"]} of #{meta["total"]} repos read, #{meta["blind"]} blind; snapshot #{state}#{age_words(meta["age_secs"])} old"
  end
end

@doc """
outcome: What a query found. An unread repo in scope makes nothing blind, never empty.

    outcome(3, 0, true) #=> "found"
    outcome(3, 2, true) #=> "found"
    outcome(0, 0, true) #=> "empty"
    outcome(0, 1, true) #=> "blind"
    outcome(0, 0, false) #=> "blind"
"""
def outcome(matched, blind_in_scope, snapshot)
  if not snapshot
    "blind"
  elsif matched > 0
    "found"
  elsif blind_in_scope > 0
    "blind"
  else
    "empty"
  end
end

@doc """
house_orgs: Orgs whose repos are only ever reported. Configuration adds to this list and cannot empty it.

    house_orgs #=> ["akeylesslabs"]
"""
def house_orgs()
  ["akeylesslabs"]
end

@doc """
context: What judging needs from the host: the clock, who the operator is, and the orgs configured report-only on top of the house's.

    context(1, ["me"], ["x"])["report_only_orgs"] #=> ["akeylesslabs", "x"]
"""
def context(now, own, orgs)
  {
    "now" => now,
    "own" => own,
    "report_only_orgs" => unique(append(house_orgs, orgs))
  }
end

@doc """
ctx_fixture: The context the rules' own examples and the tests are judged in.
"""
def ctx_fixture()
  context(1000 * 3600, ["self"], [])
end

@doc """
touched_line: The sentence for one repo: how many items it holds of each verdict.
"""
def touched_line(group)
  rows = group[1]
  words = map(
    (p) -> "#{p[1]} #{p[0]}",
    map(
      (v) -> [v, size(filter((r) -> r[1] == v, rows))],
      unique(map((r) -> r[1], rows))
    )
  )
  "tend sprawl: #{group[0]} holds #{join(words, ", ")}; tend sprawl --repo #{group[0]}."
end

@doc """
touched_lines: One line per repo a session touched, with what it holds at warn or worse. Each row is `[repo, verdict, rank, announce]`.

    touched_lines([]) #=> []
"""
def touched_lines(rows)
  loud = filter((r) -> r[3] and r[2] <= 1, rows)
  map(touched_line, group_by(loud, first))
end

@doc """
item: An item of ours with plain fields, overlaid with the ones a test or an example sets.

    item("branch", {"ahead" => 2})["ahead"] #=> 2
"""
def item(kind, fields)
  overlay(
    {
      "kind" => kind,
      "org" => "pleme-io",
      "repo" => "r",
      "path" => "/p",
      "ref" => "x",
      "branch" => "x",
      "base" => "origin/main",
      "author" => "self",
      "age_hours" => 500
    },
    fields
  )
end

@doc """
example_failure: The failure of one example, in a list, when its item gets another verdict.
"""
def example_failure(rule, ex, rules, ctx)
  fields = stringed(ex["item"])
  kind = fields["kind"] or first(rule["kinds"])
  got = classified(enriched(item(kind, fields), ctx), rules)["verdict"]
  if got == ex["expect"]
    []
  else
    [
      {
        "rule" => rule["name"],
        "item" => to_s(fields),
        "expected" => ex["expect"],
        "got" => got
      }
    ]
  end
end

@doc """
rule_failures: The failures of a rule's examples. A rule none of whose examples reach its own verdict fails too.
"""
def rule_failures(rule, rules, ctx)
  examples = rule["examples"]
  shown = flat_map(examples, (ex) -> example_failure(rule, ex, rules, ctx))
  claims = any?((ex) -> ex["expect"] == rule["verdict"], examples)
  if claims
    shown
  else
    append(
      shown,
      [
        {
          "rule" => rule["name"],
          "item" => "",
          "expected" => rule["verdict"],
          "got" => "no example reaches this rule's own verdict"
        }
      ]
    )
  end
end

@doc """
validate: Every standing rule's examples, run through the whole chain. Fails a rule whose example does not hold and any refused entry.

    validate([], open_branch_default)["ok"] #=> true
    validate([], {"enabled" => false, "max_age_hours" => 48})["ok"] #=> true
"""
def validate(entries, open)
  out = rules_with(entries, open)
  rules = out[:rules]
  failures = flat_map(rules, (r) -> rule_failures(r, rules, ctx_fixture))
  {
    "ok" => is_empty(failures) and is_empty(out[:refusals]),
    "rules" => map((r) -> r["name"], rules),
    "off" => out[:off],
    "refusals" => out[:refusals],
    "failures" => failures
  }
end

@doc """
one: The verdict on one item under the rules tend ships with, for the tests.
"""
def one(kind, fields)
  verdict_of(judge([item(kind, fields)], rules_of([]), ctx_fixture)[0])
end

test "the empty input judges to nothing and the built-in rules validate"
  assert judge([], rules_of([]), ctx_fixture) == []
  assert classes([]) == []
  assert validate([], open_branch_default)["ok"]
  assert validate([], open_branch_default)["failures"] == []
end

test "a rebased and landed branch is landed though ancestry says unmerged"
  assert one("branch", {"ahead" => 5, "unique" => 0, "merges" => 0}) == "landed"
  assert one("remote-branch", {"ahead" => 5, "unique" => 0, "merges" => 0}) ==
    "landed"
end

test "unique commits past the age alert, and an unknown count is never read as landed"
  assert one("branch", {"ahead" => 56, "unique" => 56, "merges" => 0}) ==
    "overdue-branch"
  assert one("branch", {"ahead" => 5}) == "overdue-branch"
  assert one("branch", {"ahead" => 5, "unique" => 0}) == "overdue-branch"
  assert one("branch", {}) == "overdue-branch"
  assert one("remote-branch", {"ahead" => 5}) == "overdue-branch"
end

test "a branch of unread age lingers rather than alerting"
  assert one("branch", {"age_hours" => nil, "ahead" => 5}) == "lingering"
end

@doc """
with_open: The verdict on one item with the overdue rule set as given, for the tests.
"""
def with_open(kind, fields, open)
  verdict_of(judge([item(kind, fields)], rules_with([], open), ctx_fixture)[0])
end

test "an own branch not landed alerts at the configured age, and off it lingers as before"
  on = {"enabled" => true, "max_age_hours" => 48}
  off = {"enabled" => false, "max_age_hours" => 48}
  wide = {"enabled" => true, "max_age_hours" => 120}
  open = {"age_hours" => 48, "ahead" => 2}
  assert with_open("branch", open, on) == "overdue-branch"
  assert with_open("branch", {"age_hours" => 47, "ahead" => 2}, on) == "active"
  assert with_open("branch", open, off) == "active"
  assert with_open("branch", {"age_hours" => 72, "ahead" => 2}, off) ==
    "lingering"
  assert with_open("branch", {"age_hours" => 100, "ahead" => 2}, wide) ==
    "active"
  assert with_open("branch", {"age_hours" => 48, "ahead" => 0}, on) == "landed"
  assert with_open("branch", {"author" => "someone", "ahead" => 2}, on) ==
    "foreign-author"
  assert with_open("branch", {"org" => "akeylesslabs", "ahead" => 2}, on) ==
    "lingering"
  assert rules_with([], off)[:off] == ["overdue-branch"]
  assert validate([], off)["ok"]
  assert validate([], wide)["ok"]
end

test "an overdue branch alerts by name, once for its local and origin copies"
  rows = [
    ["overdue-branch", "pleme-io/tend", "wip/x", 50, false],
    ["overdue-branch", "pleme-io/tend", "wip/x", 60, true],
    ["overdue-branch", "pleme-io/nix", "y", 49, false]
  ]
  lines = alert_lines(rows, 5)
  assert size(lines) == 2
  assert includes(first(lines), "pleme-io/tend wip/x, 2d old, pushed")
  assert includes(lines[1], "pleme-io/nix y, 2d old, local only")
  capped = alert_lines(rows, 1)
  assert size(capped) == 2
  assert includes(capped[1], "1 more")
end

test "a branch of merges alone is not landed by the patch comparison"
  assert one("branch", {"ahead" => 2, "unique" => 0, "merges" => 2}) ==
    "overdue-branch"
end

test "young work is active whatever it carries, and the threshold itself is overdue"
  assert one("branch", {"age_hours" => 47, "ahead" => 0}) == "active"
  assert one(
    "branch",
    {"age_hours" => 48, "ahead" => 1, "unique" => 1, "merges" => 0}
  ) == "overdue-branch"
end

test "an age is the clock against the commit, in whole hours"
  raw = item("branch", {"committed_unix" => 900 * 3600 + 1})
  assert enriched(raw, ctx_fixture)["age_hours"] == 99
end

test "another author is foreign and report-only, and a landed one is still only reported"
  row = nth(
    0,
    judge(
      [item("branch", {"author" => "someone", "ahead" => 0})],
      rules_of([]),
      ctx_fixture
    )
  )
  assert verdict_of(row) == "foreign-author"
  assert row[4]
  assert not includes(row[3], "-D")
end

test "an unread author is treated as foreign"
  assert one("branch", {"author" => nil, "ahead" => 0}) == "foreign-author"
end

@doc """
destructive?: Whether a command deletes something.

    destructive?("git branch -D x") #=> true
    destructive?("git log") #=> false
"""
def destructive?(text)
  any?(
    (w) -> includes(text, w),
    [
      "-D",
      "--delete",
      "stash drop",
      "worktree remove",
      "worktree prune",
      "update-ref -d"
    ]
  )
end

test "no protected item in any class gets a command that deletes"
  variants = [
    item("branch", {"ahead" => 0}),
    item("remote-branch", {"ahead" => 0}),
    item("stash", {"message" => "retire-spec-autostash-1"}),
    item("stash", {"message" => "mine"}),
    item("worktree", {"exists" => false}),
    item("worktree", {"exists" => true, "dirty" => false}),
    item("backup-ref", {}),
    item("default-branch", {"no_merge_base" => true})
  ]
  protected = map((v) -> assoc(v, "org", "akeylesslabs"), variants)
  rows = judge(protected, rules_of([]), ctx_fixture)
  assert size(rows) == 8
  assert every?((r) -> r[4], rows)
  assert not any?((r) -> destructive?(r[3]), rows)
  controls = judge(variants, rules_of([]), ctx_fixture)
  assert any?((r) -> destructive?(r[3]), controls)
end

test "an operator rule that suggests a delete cannot reach a protected item"
  greedy = rule(
    "greedy",
    {
      verdict: "greedy",
      kinds: ["branch"],
      severity: "warn",
      next: "git branch -D {branch}",
      examples: [example({kind: "branch"}, "greedy")]
    }
  )
  rules = rules_of([greedy])
  row = nth(
    0,
    judge([item("branch", {"org" => "akeylesslabs"})], rules, ctx_fixture)
  )
  assert verdict_of(row) == "greedy"
  assert not destructive?(row[3])
  mine = judge([item("branch", {})], rules, ctx_fixture)[0]
  assert destructive?(mine[3])
end

test "bulk sweep stashes are told from individual ones by their message"
  assert one("stash", {"message" => "On main: claude-fleet-clean-3"}) ==
    "bulk-sweep-stash"
  assert one("stash", {"message" => "On x: retire-spec-autostash-2"}) ==
    "bulk-sweep-stash"
  assert one("stash", {"message" => "WIP on main: abc"}) == "individual-stash"
  assert one("stash", {}) == "individual-stash"
end

test "worktrees, backup refs and a rewritten origin"
  assert one("worktree", {"exists" => false}) == "dead-worktree"
  assert one("worktree", {"exists" => true, "dirty" => true}) ==
    "dirty-worktree"
  assert one("worktree", {"exists" => true, "dirty" => false}) ==
    "idle-worktree"
  assert one("backup-ref", {}) == "backup-ref"
  assert one("default-branch", {"no_merge_base" => true}) ==
    "default-branch-diverged"
  assert one("default-branch", {}) == "unclassified"
end

test "a clone long unfetched or long behind alerts, a fresh one is catching up"
  assert one("clone", {"fetched_unix" => 0}) == "stale-fetch"
  assert one("clone", {"behind" => 2, "committed_unix" => 0}) ==
    "behind-upstream"
  assert one("clone", {"behind" => 0, "committed_unix" => 0}) == "catching-up"
  assert one("clone", {}) == "catching-up"
end

test "off and tune reach one rule and leave the rest"
  off = {"entry" => "off", "name" => "active", "value" => {"target" => "rule"}}
  tuned = {
    "entry" => "tune",
    "name" => "active",
    "value" => {
      "target" => "rule",
      "fields" => {"scope" => {"max_age_hours" => 5}}
    }
  }
  young = [item("branch", {"age_hours" => 10, "ahead" => 0})]
  plain = judge(young, rules_of([]), ctx_fixture)
  assert verdict_of(plain[0]) == "active"
  assert verdict_of(judge(young, rules_of([off]), ctx_fixture)[0]) == "landed"
  assert verdict_of(judge(young, rules_of([tuned]), ctx_fixture)[0]) == "landed"
  assert rules_of([off])[:off] == ["active"]
end

test "a bad entry is refused alone and its siblings stand"
  bad = {"entry" => "rule", "name" => "bad", "value" => {"verdict" => "x"}}
  out = rules_of([bad])
  assert size(out[:refusals]) > 0
  assert includes(first(out[:refusals]), "bad")
  assert size(out[:rules]) == size(rules_of([])[:rules])
end

test "validate fails a rule whose example does not hold, and one with no reach"
  wrong = {
    "entry" => "rule",
    "name" => "wrong",
    "value" => {
      "verdict" => "wrong",
      "kinds" => ["stash"],
      "when" => [["message", "contains_any", ["zzz"]]],
      "severity" => "info",
      "examples" => [
        {"item" => {"kind" => "stash", "message" => "aaa"}, "expect" => "wrong"}
      ]
    }
  }
  out = validate([wrong], open_branch_default)
  assert not out["ok"]
  assert first(out["failures"])["rule"] == "wrong"
  assert first(out["failures"])["got"] == "individual-stash"
end

test "a clause on an op that does not exist is refused"
  bad = {
    "entry" => "rule",
    "name" => "bad-op",
    "value" => {
      "verdict" => "x",
      "kinds" => ["stash"],
      "when" => [["message", "nope", 1]],
      "severity" => "info",
      "examples" => [{"item" => {}, "expect" => "x"}]
    }
  }
  assert not validate([bad], open_branch_default)["ok"]
end

test "scope narrows by org, repo, ref glob and author"
  scoped = rule(
    "scoped",
    {
      verdict: "scoped",
      kinds: ["branch"],
      scope: {
        org: ["pleme-io"],
        repo: ["te*"],
        ref: ["wip/*"],
        author: ["self"]
      },
      severity: "info",
      examples: [
        example({kind: "branch", repo: "tend", ref: "wip/a"}, "scoped"),
        example(
          {kind: "branch", repo: "blue", ref: "wip/a", ahead: 0},
          "landed"
        )
      ]
    }
  )
  assert validate([scoped], open_branch_default)["ok"]
end

test "classes count items and the repos that hold them, worst first"
  rows = [
    ["landed", "warn", 1, true, "a"],
    ["landed", "warn", 1, true, "a"],
    ["landed", "warn", 1, true, "b"],
    ["bulk", "info", 2, true, "a"],
    ["gone", "alert", 0, true, "c"]
  ]
  out = classes(rows)
  assert map((c) -> c["verdict"], out) == %w[gone landed bulk]
  assert out[1]["count"] == 3
  assert out[1]["repos"] == 2
end

test "the session lines are one per class, never per branch, and quiet classes stay out"
  cls = [
    {
      "verdict" => "landed",
      "severity" => "warn",
      "count" => 40,
      "repos" => 9,
      "announce" => true
    },
    {
      "verdict" => "active",
      "severity" => "info",
      "count" => 3,
      "repos" => 1,
      "announce" => false
    }
  ]
  meta = {
    "snapshot" => true,
    "stale" => false,
    "blind" => 0,
    "total" => 10,
    "age_secs" => 60
  }
  assert session_lines(cls, meta) ==
    ["tend sprawl: 40 landed in 9 repos (warn); tend sprawl --verdict landed."]
end

test "a stale snapshot and a blind repo both say so"
  meta = {
    "snapshot" => true,
    "stale" => true,
    "why" => "The daemon runs; its last cycle was throttled.",
    "blind" => 2,
    "total" => 10,
    "age_secs" => 7200
  }
  lines = session_lines([], meta)
  assert size(lines) == 2
  assert includes(first(lines), "2h old")
  assert includes(first(lines), "may be behind")
  assert includes(first(lines), "throttled")
  assert includes(lines[1], "2 repos blind of 10")
end

test "the outcome is blind when an unread repo could hold the answer"
  assert outcome(0, 0, true) == "empty"
  assert outcome(0, 1, true) == "blind"
  assert outcome(1, 1, true) == "found"
  assert outcome(0, 0, false) == "blind"
end
