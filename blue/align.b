use("junjo", %i[sort sort_stable_by])
use("retsu", %i[first flat_map is_empty rest size])

@doc """
edge_repo: The repo that depends, in an edge.

    edge_repo(["a", "b"]) #=> "a"
"""
def edge_repo(e)
  first(e)
end

@doc """
edge_dep: The repo it depends on, in an edge.

    edge_dep(["a", "b"]) #=> "b"
"""
def edge_dep(e)
  e[1]
end

@doc """
pin_repo: The repo that holds a pin.

    pin_repo(["a", "serde", "1.0"]) #=> "a"
"""
def pin_repo(p)
  first(p)
end

@doc """
pin_item: What a pin names.

    pin_item(["a", "serde", "1.0"]) #=> "serde"
"""
def pin_item(p)
  p[1]
end

@doc """
pin_version: The version a pin holds.

    pin_version(["a", "serde", "1.0"]) #=> "1.0"
"""
def pin_version(p)
  p[2]
end

@doc """
lookup: The value under a key, or the fallback where there is none.

    lookup({"a" => 1}, "b", 0) #=> 0
"""
def lookup(m, k, fallback)
  v = get(m, k)
  if v.nil?
    fallback
  else
    v
  end
end

@doc """
mark: A set with one more member.

    has(mark({}, "a"), "a") #=> true
"""
def mark(set, k)
  assoc(set, k, true)
end

@doc """
has: Whether a set holds a member.

    has({}, "a") #=> false
"""
def has(set, k)
  get(set, k) == true
end

@doc """
members: The members of a set.

    members(mark({}, "a")) #=> ["a"]
"""
def members(set)
  map(first, map_entries(set))
end

@doc """
grow: A map of lists with a value put first in the list under a key.

    grow({"a" => [1]}, "a", 2) #=> {"a" => [2, 1]}
"""
def grow(m, k, v)
  assoc(m, k, cons(v, lookup(m, k, [])))
end

@doc """
down_map: The repos each repo depends on.

    down_map([["a", "b"]]) #=> {"a" => ["b"]}
"""
def down_map(edges)
  reduce((m, e) -> grow(m, edge_repo(e), edge_dep(e)), {}, edges)
end

@doc """
up_map: The repos that depend on each repo.

    up_map([["a", "b"]]) #=> {"b" => ["a"]}
"""
def up_map(edges)
  reduce((m, e) -> grow(m, edge_dep(e), edge_repo(e)), {}, edges)
end

@doc """
spread: Every repo reachable from the frontier in either direction, added to the ones seen.
"""
def spread(down, up, frontier, seen)
  if is_empty(frontier)
    seen
  else
    n = first(frontier)
    fresh = filter(
      (x) -> has(seen, x) == false,
      append(lookup(down, n, []), lookup(up, n, []))
    )
    spread(down, up, append(fresh, rest(frontier)), reduce(mark, seen, fresh))
  end
end

@doc """
tree_ids: The tree each repo belongs to, named by the first of its repos met. Two repos share a tree when edges join them.

    tree_ids({"a" => ["b"]}, {"b" => ["a"]}, %w[a b c]) #=> {"a" => "a", "b" => "a", "c" => "c"}
"""
def tree_ids(down, up, ns)
  reduce(
    fn(ids, n)
      if get(ids, n).nil?
        reduce(
          (acc, k) -> assoc(acc, k, n),
          ids,
          members(spread(down, up, [n], mark({}, n)))
        )
      else
        ids
      end
    end,
    {},
    ns
  )
end

@doc """
walk: The waves of repos, each wave depending only on the ones before it, and the repos a cycle keeps out.

    walk({"a" => ["b"]}, %w[a b], {}, []) #=> [[["b"], ["a"]], []]
    walk({"a" => ["b"], "b" => ["a"]}, %w[a b], {}, []) #=> [[], ["a", "b"]]
"""
def walk(down, remaining, done, waves)
  if is_empty(remaining)
    [waves, []]
  else
    ready = filter(
      fn(n)
        size(filter((d) -> has(done, d) == false, lookup(down, n, []))) == 0
      end,
      remaining
    )
    if is_empty(ready)
      [waves, remaining]
    else
      readyset = reduce(mark, {}, ready)
      walk(
        down,
        filter((n) -> has(readyset, n) == false, remaining),
        reduce(mark, done, ready),
        append(waves, [ready])
      )
    end
  end
end

@doc """
wave_index: The number of the wave each repo is in, counted from `i`.

    wave_index([["b"], ["a"]], 0, {}) #=> {"b" => 0, "a" => 1}
"""
def wave_index(waves, i, acc)
  if is_empty(waves)
    acc
  else
    wave_index(
      rest(waves),
      i + 1,
      reduce((m, n) -> assoc(m, n, i), acc, first(waves))
    )
  end
end

@doc """
ordered_edge: Whether a dependency comes in an earlier wave than the repo that needs it. An edge with an end in no wave passes.

    ordered_edge({"a" => 1, "b" => 0}, ["a", "b"]) #=> true
    ordered_edge({"a" => 0, "b" => 0}, ["a", "b"]) #=> false
"""
def ordered_edge(index, e)
  r = get(index, edge_repo(e))
  d = get(index, edge_dep(e))
  if r.nil? or d.nil?
    true
  else
    d < r
  end
end

@doc """
is_topological: Whether every edge is ordered.

    is_topological([["a", "b"]], {"a" => 1, "b" => 0}) #=> true
"""
def is_topological(edges, index)
  size(filter((e) -> ordered_edge(index, e) == false, edges)) == 0
end

@doc """
covers: Whether every repo is in a wave.

    covers(%w[a b], {"a" => 0}) #=> false
"""
def covers(ns, index)
  size(filter((n) -> get(index, n).nil?, ns)) == 0
end

@doc """
tally: How many times each version is held.

    tally(%w[1 2 1]) #=> {"1" => 2, "2" => 1}
"""
def tally(versions)
  reduce((m, v) -> assoc(m, v, lookup(m, v, 0) + 1), {}, versions)
end

@doc """
distinct: The versions held, each once, sorted.

    distinct(%w[2 1 2]) #=> ["1", "2"]
"""
def distinct(versions)
  sort(members(reduce(mark, {}, versions)))
end

@doc """
target_of: The version most repos hold, which the others move to; the last in sort order wins a tie.

    target_of(%w[1 2 1]) #=> "1"
    target_of(%w[1 2]) #=> "2"
"""
def target_of(versions)
  counts = tally(versions)
  reduce(
    fn(best, v)
      if get(counts, v) >= get(counts, best)
        v
      else
        best
      end
    end,
    first(distinct(versions)),
    distinct(versions)
  )
end

@doc """
by_key: The values grouped under the key each one gives.
"""
def by_key(key, xs)
  reduce((m, x) -> grow(m, key(x), x), {}, xs)
end

@doc """
skew_in: The skew of one item in one tree, in a list: its target, who holds which version, and the moves that end it. One version held by all is no skew.

    skew_in({}, "serde", [["a", "serde", "1"]]) #=> []
"""
def skew_in(index, item, group)
  versions = map(pin_version, group)
  if size(distinct(versions)) < 2
    []
  else
    target = target_of(versions)
    [
      [
        item,
        target,
        map(
          fn(v)
            [v, sort(map(pin_repo, filter((p) -> pin_version(p) == v, group)))]
          end,
          distinct(versions)
        ),
        sort_stable_by(
          (m) -> first(m),
          map(
            fn(p)
              [
                get(index, pin_repo(p)),
                pin_repo(p),
                item,
                pin_version(p),
                target
              ]
            end,
            filter((p) -> pin_version(p) != target, group)
          )
        )
      ]
    ]
  end
end

@doc """
skews_of: The skew of every item in every tree. A repo in no wave is left out.

    skews_of({}, {}, []) #=> []
"""
def skews_of(index, ids, pins)
  usable = filter(
    fn(p)
      get(ids, pin_repo(p)).nil? == false and
        get(index, pin_repo(p)).nil? == false
    end,
    pins
  )
  per_item = by_key(pin_item, usable)
  flat_map(
    sort(members(per_item)),
    fn(item)
      flat_map(
        sort(
          members(
            reduce(
              mark,
              {},
              map((p) -> get(ids, pin_repo(p)), get(per_item, item))
            )
          )
        ),
        fn(id)
          skew_in(
            index,
            item,
            filter((p) -> get(ids, pin_repo(p)) == id, get(per_item, item))
          )
        end
      )
    end
  )
end

@doc """
propose: The whole plan: the waves, the skews, the moves in the order they must land, and the repos stuck in a cycle. An order that breaks an edge is refused.

    propose([], [], []) #=> ["ok", [], [], [], []]
"""
def propose(ns, edges, pins)
  down = down_map(edges)
  walked = walk(down, ns, {}, [])
  waves = first(walked)
  stuck = walked[1]
  index = wave_index(waves, 0, {})
  placed = filter((n) -> get(index, n).nil? == false, ns)
  free = filter((e) -> get(index, edge_repo(e)).nil? == false, edges)
  if is_topological(free, index) and covers(placed, index)
    ids = tree_ids(down_map(free), up_map(free), placed)
    found = skews_of(index, ids, pins)
    [
      "ok",
      waves,
      map((s) -> [first(s), s[1], s[2]], found),
      sort_stable_by((m) -> first(m), flat_map(found, (s) -> s[3])),
      stuck
    ]
  else
    %w[refused order]
  end
end

test "dependencies come before dependents, wave by wave"
  edges = [%w[app lib], %w[lib base], %w[tool base]]
  ns = %w[app base lib tool]
  out = propose(ns, edges, [])
  assert out[1] == [["base"], %w[lib tool], ["app"]]
  assert out[4] == []
end

test "a cycle and what hangs off it are named, other trees stand"
  edges = [%w[a b], %w[b c], %w[c a], %w[d a], %w[x y]]
  ns = %w[a b c d x y]
  out = propose(ns, edges, [])
  assert out[1] == [["y"], ["x"]]
  assert out[4] == %w[a b c d]
end

test "a wrong order is caught by the checker"
  edges = [%w[app lib]]
  assert is_topological(edges, wave_index([["app"], ["lib"]], 0, {})) == false
  assert is_topological(edges, wave_index([["lib"], ["app"]], 0, {})) == true
  assert covers(%w[app lib], wave_index([["lib"]], 0, {})) == false
end

test "trees are the connected parts of the dependency graph"
  edges = [%w[app lib], %w[x y]]
  ids = tree_ids(down_map(edges), up_map(edges), %w[app lib x y])
  assert ids["app"] == "app"
  assert ids["lib"] == "app"
  assert ids["x"] == "x"
  assert ids["y"] == "x"
end

test "a pin that differs inside one tree is proposed for alignment, dependency first"
  edges = [%w[app lib], %w[lib base]]
  pins = [
    %w[lib flake:base r1],
    %w[app flake:base r2],
    %w[app crate:kit k1],
    %w[lib crate:kit k1]
  ]
  out = propose(%w[app base lib], edges, pins)
  assert first(out) == "ok"
  assert out[3] == [[1, "lib", "flake:base", "r1", "r2"]]
end

test "the pin most repos hold is the target, and the highest breaks a tie"
  edges = [%w[a root], %w[b root], %w[c root]]
  ns = %w[a b c root]
  majority = [%w[a i x], %w[b i y], %w[c i y]]
  assert first(propose(ns, edges, majority)[2])[1] == "y"
  tie = [%w[a i x], %w[b i y]]
  assert first(propose(ns, edges, tie)[2])[1] == "y"
end

test "pins in different trees never skew each other"
  edges = [%w[a lib1], %w[b lib2]]
  pins = [%w[a i x], %w[b i y]]
  out = propose(%w[a b lib1 lib2], edges, pins)
  assert out[2] == []
  assert out[3] == []
end

test "equal pins propose nothing"
  edges = [%w[a lib]]
  pins = [%w[a i x], %w[lib i x]]
  assert propose(%w[a lib], edges, pins)[3] == []
end

test "a skew in a healthy tree is proposed while another tree is cyclic"
  edges = [%w[a b], %w[b a], %w[app lib]]
  pins = [%w[app i x], %w[lib i y]]
  out = propose(%w[a app b lib], edges, pins)
  assert out[3] == [[1, "app", "i", "x", "y"]]
  assert out[4] == %w[a b]
end
