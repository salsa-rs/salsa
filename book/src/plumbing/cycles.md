# Cycles

## Cross-thread blocking

When thread `T1` requests a query `Q` that thread `T2` is executing,
`Runtime::block` checks whether `T2` is waiting for `T1`, directly or indirectly.
If so, making `T1` wait for `T2` would create a cycle and `Runtime::block`
returns `BlockResult::Cycle`. If there is no cycle, it returns
`BlockResult::Running` and `T1` calls `Running::block_on` to wait for `Q`.

When `T1` wakes up, it retries the read. Usually it can now read the
cached value of `Q`. It can also wake up before `Q` completes if a lock
transfer would create a cycle.

## Cycle detection

When a thread `T1` attempts to execute a query `Q`, it will try to load the value for `Q` from the memoization tables. If it finds that `Q` is currently being computed, this indicates a potential cycle. `T1` will then try to block on the query `Q`:

* If `Q` is also being computed by `T1`, then there is a cycle.
* Otherwise, if `Q` is being computed by some other thread `T2`, we have to check whether `T2` is (transitively) blocked on `T1`. If so, there is a cycle.

For example, if `T2` is waiting for a query on `T3` and `T3` is waiting for a
query on `T1`, then `T1` cannot wait for `T2`.
If Salsa detects a cycle, it uses the tracked function's cycle strategy.

## Why a query can stay locked after it returns

Suppose `H` calls `Q` and `Q` calls `H` again. We call `H` the *cycle head*.
With fixed-point iteration, the first recursive call returns the value from
`H`'s `cycle_initial` function. On later iterations, it returns `H`'s result
from the previous iteration. Since `Q` depends on that value, its result
is *provisional* until `H`'s value stabilizes.

While `T2` computes `Q`, it holds a lock that prevents `T1` from running
`Q` at the same time. When `Q` returns to `H`, it transfers its lock to `H`.
Now `H` can keep `Q` locked across iterations. The dependency graph records
that `T1` needs `Q`. If `H` transfers its own lock, Salsa can still find the
thread that `T1` depends on by looking up who owns each lock in turn.

Suppose `H` calls `Q` again in the next iteration. Waiting for `H` would
make `T2` wait for itself. Instead, `T2` *claims* `Q` in the sync table.
This gives `T2` exclusive permission to check the provisional result and
run `Q` again if needed. The claim itself leaves `Q`'s lock with `H`.

If `T2` can reuse the result, it releases the claim. Otherwise it keeps
the same claim and detaches `Q`'s lock from `H` before running `Q`.
`H` keeps its own lock, but releasing it can no longer release `Q`.
