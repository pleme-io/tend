use("retsu", %i[first flat_map indexes zip])

@doc """
bytes_of: The size of a target dir.

    bytes_of([9, 60, false, "free"]) #=> 9
"""
def bytes_of(c)
  first(c)
end

@doc """
age_of: The seconds since a target dir was last written.

    age_of([9, 60, false, "free"]) #=> 60
"""
def age_of(c)
  c[1]
end

@doc """
lock_held: Whether a build holds the dir's lock.

    lock_held([9, 60, false, "free"]) #=> false
"""
def lock_held(c)
  c[2]
end

@doc """
process_of: What the processes say of the dir: used, free, or unseen when they could not be read.

    process_of([9, 60, false, "free"]) #=> "free"
"""
def process_of(c)
  c[3]
end

@doc """
max_idle: The idle time past which a dir goes.

    max_idle([4, 3, 2, 1]) #=> 4
"""
def max_idle(p)
  first(p)
end

@doc """
budget: The bytes all dirs may hold together.

    budget([4, 3, 2, 1]) #=> 3
"""
def budget(p)
  p[1]
end

@doc """
pressure_budget: The bytes they may hold while the disk is under pressure.

    pressure_budget([4, 3, 2, 1]) #=> 2
"""
def pressure_budget(p)
  p[2]
end

@doc """
active_window: The age under which a dir counts as in use.

    active_window([4, 3, 2, 1]) #=> 1
"""
def active_window(p)
  p[3]
end

@doc """
removes: Whether a verdict deletes the dir.

    removes("remove-idle") #=> true
    removes("keep") #=> false
"""
def removes(v)
  v == "remove-idle" or v == "remove-over-budget"
end

@doc """
effective_budget: The budget in force: the pressure budget when the disk is under pressure and it is the smaller one.

    effective_budget([0, 100, 30, 0], true) #=> 30
    effective_budget([0, 100, 30, 0], false) #=> 100
"""
def effective_budget(p, pressured)
  if pressured and pressure_budget(p) < budget(p)
    pressure_budget(p)
  else
    budget(p)
  end
end

@doc """
verdict_of: The verdict on one dir before the budget is read. Any sign of use keeps it, and processes that could not be read count as use.

    verdict_of([100, 0, 0, 10], [1, 200, true, "free"]) #=> "in-use-lock"
    verdict_of([100, 0, 0, 10], [1, 200, false, "unseen"]) #=> "in-use-unseen"
    verdict_of([100, 0, 0, 10], [1, 200, false, "free"]) #=> "remove-idle"
"""
def verdict_of(p, c)
  if lock_held(c)
    "in-use-lock"
  elsif process_of(c) == "used"
    "in-use-process"
  elsif process_of(c) == "unseen"
    "in-use-unseen"
  elsif age_of(c) < active_window(p)
    "in-use-recent"
  elsif age_of(c) > max_idle(p)
    "remove-idle"
  else
    "keep"
  end
end

@doc """
kept_bytes: The bytes that stay once every removal is done.

    kept_bytes([[4], [6]], %w[keep remove-idle]) #=> 4
"""
def kept_bytes(cands, verdicts)
  reduce(
    fn(acc, cv)
      if removes(cv[1])
        acc
      else
        acc + bytes_of(first(cv))
      end
    end,
    0,
    zip(cands, verdicts)
  )
end

@doc """
removal_order: The dirs the budget may take, the longest idle first and the largest first among equals. A dir in use is never one.
"""
def removal_order(cands, verdicts)
  rows = zip(indexes(cands), zip(cands, verdicts))
  keep = filter((r) -> r[1][1] == "keep", rows)
  largest = sort_keyed((r) -> -bytes_of(first(r[1])), keep)
  map(
    (r) -> [first(r), first(r[1])],
    sort_keyed((r) -> -age_of(first(r[1])), largest)
  )
end

@doc """
trim_one: The next dir taken when the total is still over the limit.

    trim_one([{}, 10], [0, [4]], 8) #=> [{0 => true}, 6]
    trim_one([{}, 8], [0, [4]], 8) #=> [{}, 8]
"""
def trim_one(acc, row, limit)
  if acc[1] <= limit
    acc
  else
    [assoc(first(acc), first(row), true), acc[1] - bytes_of(row[1])]
  end
end

@doc """
trim: The verdicts after dirs are taken in order until the total fits the limit, and that total.

    trim(%w[keep keep], [[1, [6]]], 10, 5) #=> [["keep", "remove-over-budget"], 4]
"""
def trim(verdicts, order, after, limit)
  trimmed = reduce((acc, row) -> trim_one(acc, row, limit), [{}, after], order)
  over = first(trimmed)
  final = map(
    fn(p)
      if get(over, first(p)).nil?
        p[1]
      else
        "remove-over-budget"
      end
    end,
    zip(indexes(verdicts), verdicts)
  )
  [final, trimmed[1]]
end

@doc """
decide: The verdict on every dir, the bytes before and after, the budget used, and whether what stays is still over it.
"""
def decide(cands, p, pressured)
  verdicts = map((c) -> verdict_of(p, c), cands)
  total = reduce((acc, c) -> acc + bytes_of(c), 0, cands)
  limit = effective_budget(p, pressured)
  trimmed = trim(
    verdicts,
    removal_order(cands, verdicts),
    kept_bytes(cands, verdicts),
    limit
  )
  after = trimmed[1]
  [first(trimmed), total, after, limit, after > limit]
end

@doc """
trim_held_one: The next held row taken when the total is still over the limit. A held row is its place and its bytes.

    trim_held_one([{}, 10], [0, 4], 8) #=> [{0 => true}, 6]
"""
def trim_held_one(acc, row, limit)
  if acc[1] <= limit
    acc
  else
    [assoc(first(acc), first(row), true), acc[1] - row[1]]
  end
end

@doc """
trim_held: Which held dirs give up their incremental caches. Each row's bytes are what trimming that dir frees, zero when it may not be trimmed. The largest go first and the trim stops once the total is within the limit.

    trim_held([5, 20, 0], 40, 30) #=> [false, true, false]
    trim_held([5, 20], 25, 30) #=> [false, false]
"""
def trim_held(trimmable, after, limit)
  rows = zip(indexes(trimmable), trimmable)
  open = filter((r) -> r[1] > 0, rows)
  order = sort_keyed((r) -> -r[1], open)
  picked = first(
    reduce((acc, row) -> trim_held_one(acc, row, limit), [{}, after], order)
  )
  map((i) -> not get(picked, i).nil?, indexes(trimmable))
end

test "held dirs are trimmed largest first and only as far as the limit"
  assert trim_held([10, 30, 20], 100, 60) == [false, true, true]
  assert trim_held([10, 30, 20], 100, 75) == [false, true, false]
end

test "a dir with nothing trimmable is never picked"
  assert trim_held([0, 0], 100, 0) == [false, false]
end

test "within the limit nothing is trimmed"
  assert trim_held([10, 30], 50, 50) == [false, false]
end

@doc """
day: The seconds in a day.

    day #=> 86400
"""
def day()
  86400
end

@doc """
policy: The policy the tests judge under: 14 idle days, a budget of 100, 30 under pressure, and an hour that counts as use.
"""
def policy()
  [14 * day, 100, 30, 3600]
end

@doc """
idle: A target dir no one uses, for the tests.

    idle(5, 1) #=> [5, 86400, false, "free"]
"""
def idle(bytes, days)
  [bytes, days * day, false, "free"]
end

test "idle past the limit is removed, fresh is kept"
  out = decide([idle(10, 30), idle(10, 3)], policy, false)
  assert first(out) == %w[remove-idle keep]
  assert out[2] == 10
end

test "exactly at the idle limit is kept"
  assert first(decide([idle(10, 14)], policy, false)) == ["keep"]
end

test "over budget removes the least recently used first, and no more than needed"
  out = decide([idle(50, 2), idle(50, 9), idle(50, 5)], policy, false)
  assert first(out) == %w[keep remove-over-budget keep]
  assert out[2] == 100
  assert out[4] == false
end

test "idle removals count toward the budget"
  out = decide([idle(80, 30), idle(60, 2)], policy, false)
  assert first(out) == %w[remove-idle keep]
end

test "pressure tightens the budget"
  cands = [idle(20, 1), idle(20, 2), idle(20, 3)]
  assert first(decide(cands, policy, false)) == %w[keep keep keep]
  tight = decide(cands, policy, true)
  assert tight[3] == 30
  assert first(tight) == %w[keep remove-over-budget remove-over-budget]
end

test "pressure never loosens the budget"
  loose = [14 * day, 100, 500, 3600]
  assert decide([idle(1, 1)], loose, true)[3] == 100
end

test "at equal age the larger goes first"
  out = decide([idle(40, 5), idle(70, 5), idle(40, 1)], policy, false)
  assert first(out) == %w[keep remove-over-budget keep]
end

test "every in-use signal keeps a dir that is idle and over budget"
  locked = [500, 90 * day, true, "free"]
  used = [500, 90 * day, false, "used"]
  unseen = [500, 90 * day, false, "unseen"]
  recent = [500, 600, false, "free"]
  out = decide([locked, used, unseen, recent], policy, true)
  assert first(out) ==
    %w[in-use-lock in-use-process in-use-unseen in-use-recent]
  assert out[4] == true
end

test "a future mtime reads as in use, not idle"
  assert first(decide([[10, 0, false, "free"]], policy, false)) ==
    ["in-use-recent"]
end

@doc """
goal_of: The disk goal's state and size from a disk reading. Unread is blind, emergency pressure wins, a percent outside 1 to 99 is refused alone and acts as no goal.

    goal_of(true, 30, 100, 20, false) #=> ["met", 20]
    goal_of(true, 10, 100, 20, false) #=> ["below", 20]
    goal_of(true, 10, 100, 0, false) #=> ["off", 0]
"""
def goal_of(read, free, total, pct, pressured)
  valid = pct >= 1 and pct <= 99
  goal = if valid
    floor(total * pct / 100)
  else
    0
  end
  state = if not read
    "blind"
  elsif pressured
    "pressure"
  elsif pct == 0
    "off"
  elsif not valid
    "refused"
  elsif free < goal
    "below"
  else
    "met"
  end
  [state, goal]
end

@doc """
tightens: Whether a goal state calls for the tighter budget and for eviction.

    tightens("below") #=> true
    tightens("met") #=> false
"""
def tightens(state)
  state == "below" or state == "pressure"
end

@doc """
goal_sweep_due: Below the goal the sweep runs on the short clock. A sweep that freed nothing waits for the long clock, since measuring is the cost and the next short tick would find the same tree.

    goal_sweep_due("below", 1, 300, 300, 3600) #=> true
    goal_sweep_due("below", 0, 300, 300, 3600) #=> false
    goal_sweep_due("met", 1, 9000, 300, 3600) #=> false
"""
def goal_sweep_due(state, last_freed, elapsed, short, long)
  if state != "below"
    false
  elsif last_freed == 0
    elapsed >= long
  else
    elapsed >= short
  end
end

@doc """
need_bytes: How many bytes eviction should free. Zero when the state does not tighten; -1 when pressure leaves only the budgets to bound it.

    need_bytes("below", 10, 30) #=> 20
    need_bytes("met", 40, 30) #=> 0
    need_bytes("pressure", 10, 0) #=> -1
"""
def need_bytes(state, free, goal)
  if not tightens(state)
    0
  elsif goal > free
    goal - free
  else
    -1
  end
end

@doc """
child_key: One number for the entry `j` of dir `i`.

    child_key(2, 3) #=> 2000003
"""
def child_key(i, j)
  i * 1_000_000 + j
end

@doc """
entry_rows: The entries of one dir that its verdicts would delete, each under its key.
"""
def entry_rows(i, cands, verdicts)
  pairs = zip(indexes(cands), zip(cands, verdicts))
  picked = filter((p) -> removes(p[1][1]), pairs)
  map((p) -> [child_key(i, first(p)), first(p[1])], picked)
end

@doc """
take: The entry taken while the bytes freed are under the need; a need of -1 takes every entry.

    take([5, {}], [7, [3]], 5) #=> [5, {}]
    take([5, {}], [7, [3]], -1) #=> [8, {7 => true}]
"""
def take(acc, row, need)
  if need == -1 or first(acc) < need
    [first(acc) + bytes_of(row[1]), assoc(acc[1], first(row), true)]
  else
    acc
  end
end

@doc """
final_verdicts: The verdicts of one dir's entries once the need is met: a removal that was not taken is a keep.

    final_verdicts(0, %w[remove-idle keep], {}) #=> ["keep", "keep"]
"""
def final_verdicts(i, verdicts, taken)
  map(
    fn(p)
      if removes(p[1]) and get(taken, child_key(i, first(p))).nil?
        "keep"
      else
        p[1]
      end
    end,
    zip(indexes(verdicts), verdicts)
  )
end

@doc """
plan_caches: One verdict per child per entry. Each entry decides alone, as a target dir does; then the removals run oldest first across every entry and stop once the goal is reached.

    plan_caches([[[[10, 2000, false, "free"]], [100, 5, 5, 60]]], "below", 0, 5) #=> [["remove-idle"]]
    plan_caches([[[[10, 2000, false, "free"]], [100, 5, 5, 60]]], "met", 50, 5) #=> [["keep"]]
"""
def plan_caches(entries, state, free, goal)
  decided = map((e) -> first(decide(first(e), e[1], false)), entries)
  rows = flat_map(
    zip(indexes(entries), zip(entries, decided)),
    (t) -> entry_rows(first(t), first(first(t[1])), t[1][1])
  )
  largest = sort_keyed((r) -> -bytes_of(r[1]), rows)
  oldest = sort_keyed((r) -> -age_of(r[1]), largest)
  need = need_bytes(state, free, goal)
  taken = reduce((acc, row) -> take(acc, row, need), [0, {}], oldest)[1]
  map(
    (t) -> final_verdicts(first(t), t[1], taken),
    zip(indexes(decided), decided)
  )
end

@doc """
cache_policy: The policy the tests judge shared caches under: a budget of 30 with or without pressure.
"""
def cache_policy()
  [14 * day, 30, 30, 3600]
end

test "the goal has one state per reading"
  assert goal_of(false, 0, 0, 20, false) == ["blind", 0]
  assert goal_of(true, 1, 100, 20, true) == ["pressure", 20]
  assert goal_of(true, 1, 100, 0, false) == ["off", 0]
  assert goal_of(true, 1, 100, 100, false) == ["refused", 0]
  assert goal_of(true, 19, 100, 20, false) == ["below", 20]
  assert goal_of(true, 20, 100, 20, false) == ["met", 20]
end

test "the goal is a whole number of bytes on a real disk"
  total = 926 * 1024 * 1024 * 1024
  out = goal_of(true, 157 * 1024 * 1024 * 1024, total, 20, false)
  assert first(out) == "below"
  assert out[1] == floor(total * 20 / 100)
end

test "only below and pressure tighten"
  assert map(tightens, %w[off refused blind met below pressure]) ==
    [false, false, false, false, true, true]
end

test "a goal sweep runs on the short clock until one frees nothing"
  assert goal_sweep_due("below", -1, 0, 300, 3600) == false
  assert goal_sweep_due("below", -1, 300, 300, 3600) == true
  assert goal_sweep_due("below", 5, 299, 300, 3600) == false
  assert goal_sweep_due("below", 0, 3599, 300, 3600) == false
  assert goal_sweep_due("below", 0, 3600, 300, 3600) == true
  assert goal_sweep_due("off", 5, 9000, 300, 3600) == false
  assert goal_sweep_due("pressure", 5, 9000, 300, 3600) == false
end

test "nothing is evicted when the state does not tighten"
  e = [[idle(50, 90)], [14 * day, 0, 0, 3600]]
  assert map((s) -> plan_caches([e], s, 10, 20), %w[off refused blind met]) ==
    [[["keep"]], [["keep"]], [["keep"]], [["keep"]]]
end

test "eviction takes the oldest across entries and stops at the goal"
  a = [[idle(10, 20), idle(10, 40)], cache_policy]
  b = [[idle(10, 30)], cache_policy]
  assert plan_caches([a, b], "below", 0, 15) ==
    [%w[keep remove-idle], ["remove-idle"]]
  assert plan_caches([a, b], "below", 0, 10) == [%w[keep remove-idle], ["keep"]]
end

test "each entry trims to its own budget, oldest first"
  e = [[idle(20, 1), idle(20, 3), idle(20, 2)], cache_policy]
  assert plan_caches([e], "pressure", 0, 0) ==
    [%w[keep remove-over-budget remove-over-budget]]
end

test "an entry under budget and not idle gives nothing up"
  e = [[idle(5, 1)], cache_policy]
  assert plan_caches([e], "below", 0, 900) == [["keep"]]
end

test "every in-use signal keeps a cache child"
  rows = [
    [50, 90 * day, false, "used"],
    [50, 90 * day, false, "unseen"],
    [50, 600, false, "free"]
  ]
  assert plan_caches([[rows, cache_policy]], "pressure", 0, 0) ==
    [%w[in-use-process in-use-unseen in-use-recent]]
end
