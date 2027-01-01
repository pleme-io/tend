use("junjo", [:sort_stable_by])
use("retsu", %i[first indexes])

@doc """
age_of: The seconds since a branch's last commit.

    age_of([3600, 4]) #=> 3600
"""
def age_of(b)
  first(b)
end

@doc """
ahead_of: The commits a branch has that main does not, -1 when nobody could count them.

    ahead_of([3600, 4]) #=> 4
"""
def ahead_of(b)
  b[1]
end

@doc """
verdict_of: What a branch is: active while younger than the threshold, landed when it holds nothing main lacks, else lingering.

    verdict_of(10, [5, 2]) #=> "active"
    verdict_of(10, [20, 0]) #=> "landed"
    verdict_of(10, [20, -1]) #=> "lingering"
"""
def verdict_of(threshold, b)
  if age_of(b) < threshold
    "active"
  elsif ahead_of(b) == 0
    "landed"
  else
    "lingering"
  end
end

@doc """
decide: The verdict of each branch in the order given, and the branches' places from the oldest to the youngest.

    decide([[5, 1], [20, 0]], 10) #=> [["active", "landed"], [1, 0]]
"""
def decide(branches, threshold)
  verdicts = map((b) -> verdict_of(threshold, b), branches)
  order = sort_stable_by((i) -> -age_of(branches[i]), indexes(branches))
  [verdicts, order]
end

@doc """
hour: The seconds in an hour.

    hour #=> 3600
"""
def hour()
  3600
end

test "younger than the threshold is active, whatever it carries"
  out = decide([[3 * hour, 4], [1 * hour, 0]], 24 * hour)
  assert first(out) == %w[active active]
end

test "past the threshold with unlanded commits it lingers"
  assert first(decide([[30 * hour, 2]], 24 * hour)) == ["lingering"]
end

test "past the threshold with nothing ahead of main it is landed"
  assert first(decide([[30 * hour, 0]], 24 * hour)) == ["landed"]
end

test "an unknown ahead count is never read as landed"
  assert first(decide([[30 * hour, -1]], 24 * hour)) == ["lingering"]
end

test "exactly at the threshold it lingers"
  assert first(decide([[24 * hour, 1]], 24 * hour)) == ["lingering"]
end

test "the oldest comes first, ties keep their order"
  out = decide(
    [[2 * hour, 1], [90 * hour, 1], [2 * hour, 1], [40 * hour, 1]],
    24 * hour
  )
  assert out[1] == [1, 3, 0, 2]
end
