+++
id = "any-success-masks-partial-replica-write"
severity = "data-loss"
enforcement = "review"
scope = "code that writes the same required body or state to every local replica"
flag = "a write loop returns success when any target succeeds, before it merges paused, in-flight, skipped, or failed target outcomes"
+++

## Pattern

Code writes one item to several required local replicas. It records that one target accepted the
item and returns success, even when another target did not accept it.

```rust
for replica in replicas {
    match replica.write(item) {
        Ok(()) => wrote_any = true,
        Err(WritesPaused) => paused = true,
        Err(error) => return Err(error),
    }
}
if wrote_any {
    return Ok(Written);
}
```

## Why it is a defect

Success tells the caller that every required replica holds the item. The caller can record a
replay key, remove a source copy, or stop retries. A paused, skipped, or in-flight replica can then
stay incomplete. This reduces the configured replica count and can cause data loss when the
replica that accepted the write later fails.

## Correct form

Merge the outcome from every required target. Return full success only when every target holds the
item or accepted the write. Count an item that the target already holds as complete. If any target
is paused, skipped, or in flight, return that weaker outcome so the caller keeps retry enabled.
Keep writes idempotent so a retry can fill only the missing targets.

## Detection

Review each loop that sends one item to several required local replicas. Check the precedence of
the aggregate outcome after the loop. A success flag such as `wrote_any` or `queued_any` must not
override a weaker target outcome. Tests must use at least two targets, make one target accept the
write and make another target pause or stay in flight, then confirm that a retry fills the missing
target. No reliable scan pattern distinguishes required replicas from independent best-effort
targets.
