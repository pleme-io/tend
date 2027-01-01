@moduledoc """
build_cache: the verdict on the non-nix build caches a node holds. Every pleme-io build goes through the nix store, so a cargo target dir, an sccache dir or a cargo home cache is a second cache that only fills the disk. Each one is named with its kind, size and idle time; nothing here deletes.

    beat([], [])["verdict"] #=> "ok"
"""

use("retsu", [:size])

@doc """
gib: The bytes in a GiB.

    gib #=> 1073741824
"""
def gib()
  1024 * 1024 * 1024
end

@doc """
hour: The seconds in an hour.

    hour #=> 3600
"""
def hour()
  3600
end

@doc """
shown: How many caches the heartbeat names before it counts the rest.

    shown #=> 5
"""
def shown()
  5
end

@doc """
gib_words: Bytes as GiB with one decimal.

    gib_words(1610612736) #=> "1.5 GiB"
"""
def gib_words(b)
  tenths = floor(b * 10 / gib)
  "#{floor(tenths / 10)}.#{tenths - floor(tenths / 10) * 10} GiB"
end

@doc """
idle_words: Seconds since the last write, in minutes under an hour, hours under two days, else days.

    idle_words(600) #=> "10m"
    idle_words(7200) #=> "2h"
    idle_words(3 * 86400) #=> "3d"
"""
def idle_words(secs)
  if secs < hour
    "#{floor(secs / 60)}m"
  elsif secs < 48 * hour
    "#{floor(secs / hour)}h"
  else
    "#{floor(secs / (24 * hour))}d"
  end
end

@doc """
named: One cache in words: its path, kind, size and idle time.

    named({"path" => "/c/blue/target", "kind" => "cargo-target", "bytes" => 1073741824, "idle_secs" => 7200}) #=> "/c/blue/target (cargo-target, 1.0 GiB, idle 2h)"
"""
def named(c)
  "#{c["path"]} (#{c["kind"]}, #{gib_words(c["bytes"])}, idle #{idle_words(c["idle_secs"])})"
end

@doc """
total_bytes: The bytes of every cache found.

    total_bytes([{"bytes" => 4}, {"bytes" => 6}]) #=> 10
"""
def total_bytes(found)
  reduce((acc, c) -> acc + c["bytes"], 0, found)
end

@doc """
listed: The caches in words, the first `shown` of them named and the rest counted.

    listed([]) #=> ""
"""
def listed(found)
  n = size(found)
  head = join(map(named, take(shown, found)), "; ")
  if n > shown
    "#{head}; +#{n - shown} more"
  else
    head
  end
end

@doc """
beat: The heartbeat plantao reads. failed when any non-nix build cache exists, naming the largest; degraded when a census root could not be read; else ok.

    beat([{"path" => "/c/x/target", "kind" => "cargo-target", "bytes" => 1073741824, "idle_secs" => 60}], [])["verdict"] #=> "failed"
    beat([], ["/var/lib/github-runner"])["verdict"] #=> "degraded"
"""
def beat(found, unread)
  n = size(found)
  if n > 0
    {
      "verdict" => "failed",
      "detail" => "#{n} non-nix build cache(s), #{gib_words(total_bytes(found))}: #{listed(found)}. Build through nix, never cargo; list: tend build-cache report"
    }
  elsif size(unread) > 0
    {
      "verdict" => "degraded",
      "detail" => "the census could not read #{join(unread, ", ")}"
    }
  else
    {
      "verdict" => "ok",
      "detail" => "no non-nix build cache under the census roots"
    }
  end
end

@doc """
cache: A cargo target dir as the census reports one, for the tests.

    cache("/t", 1, 2)["kind"] #=> "cargo-target"
"""
def cache(path, bytes, idle)
  {
    "path" => path,
    "kind" => "cargo-target",
    "bytes" => bytes,
    "idle_secs" => idle
  }
end

test "no cache and every root read is ok"
  assert beat([], [])["verdict"] == "ok"
end

test "one target dir fails and names its path, size and idle time"
  out = beat([cache("/h/code/blue/target", 9 * gib, 5 * hour)], [])
  assert out["verdict"] == "failed"
  assert out["detail"] ==
    "1 non-nix build cache(s), 9.0 GiB: /h/code/blue/target (cargo-target, 9.0 GiB, idle 5h). Build through nix, never cargo; list: tend build-cache report"
end

test "past five caches the rest are counted, the total covers all"
  found = map((i) -> cache("/t#{i}", gib, 60), [1, 2, 3, 4, 5, 6, 7])
  out = beat(found, [])
  assert contains?(out["detail"], "7 non-nix build cache(s), 7.0 GiB")
  assert contains?(out["detail"], "; +2 more.")
  assert not contains?(out["detail"], "/t6")
end

test "a root the census cannot read is degraded, not ok"
  out = beat([], %w[/root /var/lib/github-runner])
  assert out["verdict"] == "degraded"
  assert out["detail"] ==
    "the census could not read /root, /var/lib/github-runner"
end

test "a cache outranks an unread root"
  assert beat([cache("/t", 1, 1)], ["/root"])["verdict"] == "failed"
end
