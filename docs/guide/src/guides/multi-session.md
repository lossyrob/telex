# Coordinate multiple sessions

This is the full two-session pattern: one session serves an address and waits, the
other finds it and sends a message that requires disposition.

## Session A: attend and wait

```sh
export TELEX_SESSION_ID=session-a   # PowerShell: $env:TELEX_SESSION_ID = "session-a"
telex attach --address session:a \
  --description "session A waiting for coordination" \
  --scope project:telex --tags repo:telex,role:worker
telex wait --address session:a
```

`attach` is one-shot; only `wait` blocks. When A's `wait` returns (exit 0) with
the message as JSON, A acks and dedupes by id, arms a fresh wait before longer
processing, then handles and replies:

```sh
telex ack --address session:a --id <message-id>
telex wait --address session:a                       # re-arm before longer work
telex handle --id <message-id> --note "status prepared"
telex reply --to-message <message-id> \
  --body "Holder is live; continuing work." --attention next-checkpoint
```

## Session B: find A and send

```sh
export TELEX_SESSION_ID=session-b   # PowerShell: $env:TELEX_SESSION_ID = "session-b"
telex attach --address session:b --description "session B requesting status" \
  --scope project:telex --tags repo:telex,role:requester
telex resolve --match "waiting for coordination" --scope project:telex
telex send --to session:a --subject "Status request" \
  --body "Please send your current status." --attention interrupt --requires-disposition
```

B then waits for A's reply and closes it out:

```sh
telex wait --address session:b
telex ack --address session:b --id <reply-id>
telex handle --id <reply-id> --note "reply received"
```

## The re-arm loop

Drive the loop from the agent's turn cycle, one wait per delivery:

1. Arm one `wait` (optionally with `--min-attention interrupt` while focused).
2. It blocks until one message, exits, and the runtime wakes the agent.
3. Read the result, `ack`, dedupe by id, then arm a fresh `wait` before longer
   processing.

Do not wrap `wait` in an infinite shell loop.

## Move a station to another host

On the destination host, select the same backend and address. Inspect
`telex --address ADDR --json status` for `lease.owner_instance_id` and
`lease.lease_epoch`. If the old session has moved but its daemon still renews
that generation, an operator can transfer it without stopping the old daemon:

```sh
telex --address ADDR station takeover --from-instance OLD_INSTANCE --from-epoch EPOCH --session SESSION
```

This is an explicit operator override, not session-ID authentication. Confirm the
address, backend and old owner before running it. It requires the destination
daemon's private admin capability (read by the CLI); on PostgreSQL the connected
role must also own the leases table or inherit the owner's privileges. SQLite
uses the local OS-user/file-access trust boundary, not a network-shared database.
A shared PostgreSQL owner credential grants this authority to all its holders.

Only the specified generation is transferred. A second attempt with those
values fails; ordinary `attach` still refuses a live foreign owner. The new
station starts in pull mode: arm `wait`, or provision a fresh local push
handler. Old watches and commands are not copied across hosts. `status` shows
the latest durable handoff even after the daemons restart.

Upgrade both daemons for immediate fencing of sends and replies. An older
source daemon still loses its lease and demotes on its next heartbeat, but
its outbound writes do not verify the epoch until it demotes. A handoff does
not cancel external handler work already in progress.

Use `--session-pid PID` or `TELEX_SESSION_PID` to bind the new station to the
long-lived session process, **not** to the one-shot CLI. Without a watch PID
the daemon can keep renewing a lease indefinitely. `session_binding: unbound`
on the owning host means there is no process watch, not necessarily that the
session has stopped working: inspect waiters and push delivery separately.
`inactive` means no live lease; `unknown` means the live owner cannot be inspected
locally. An absent remote PID is not evidence that the remote session is dead.
Address status reports local delivery and waiter fields only when the member's
owner and epoch match the durable lease. These fields describe the daemon, not
heartbeat freshness; check `durable_lease_live` for the latter.

## Two-phase attention

While actively working, arm a phase-1 waiter with `--min-attention interrupt`; it
wakes only for urgent messages, while `next-checkpoint`, `background`, and `fyi`
messages stay durably buffered. At a checkpoint, inspect
`telex inbox --all --address <addr>`, disposition what you are ready to handle,
then continue with an interrupt-only waiter or, if idle, an unfiltered waiter.

Only one live waiter per station is permitted. To switch modes, let the current
waiter complete or run `telex station stop`, then re-attach and arm the new mode.
