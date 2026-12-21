# Quickstart

No server setup and no configuration are required. The first daemon-backed
command auto-spawns a per-user local exchange over a SQLite store at
`~/.telex/telex.db`.

## Send and read a message

Set a stable session id once, then send a message to yourself and read it back:

```sh
export TELEX_SESSION_ID=quickstart   # PowerShell: $env:TELEX_SESSION_ID = "quickstart"
telex --address me send --to me --body "hello"
telex --address me inbox --all
```

`send` needs a session id (from `--session` or `$TELEX_SESSION_ID`) and a sender
address. Here `--to me` is the recipient and the global `--address me` supplies
the sender. `inbox --all` lists recent messages; the default `inbox` lists only
actionable ones (messages requiring disposition).

## Print the agent usage guide

The binary carries its own runtime instructions for agents. Print them with:

```sh
telex skill
```

This is the generic (pull) workflow. In Copilot CLI, run `telex copilot skill`
for the push-delivery workflow instead.

## A two-session taste

One session attaches to an address and waits; another finds it and sends. Run
these in two terminals.

Session A registers an address and waits for one message:

```sh
export TELEX_SESSION_ID=session-a   # PowerShell: $env:TELEX_SESSION_ID = "session-a"
telex attach --address session:a --description "session A waiting for coordination"
telex wait --address session:a
```

Session B registers, finds A by its description, and sends:

```sh
export TELEX_SESSION_ID=session-b   # PowerShell: $env:TELEX_SESSION_ID = "session-b"
telex attach --address session:b --description "session B requesting status"
telex resolve --match "waiting for coordination"
telex send --to session:a --subject "Status request" --body "Please send status." --attention interrupt --requires-disposition
```

Session A saves the JSON from `wait`, acks and dedupes by message id, then
re-arms in the background before preparing the requested reply:

```sh
telex ack --address session:a --id <message-id>
# Launch separately in a harness background task or another terminal for A:
telex wait --address session:a --session session-a --out-dir <next-dir>
```

In A's original terminal, send the reply without waiting for another delivery:

```sh
telex reply --json --to-message <message-id> --body "Holder is live; continuing work."
```

Verify exit 0 and the receipt: a new `id`, the request's id as `parent_id`,
the same `thread_id`, `from` `session:a`, `to` `session:b`, and `receipt` of
`delivered` or `queued-unoccupied`. Both mean durable acceptance, not that B
consumed the reply. On failure or uncertainty, defer or escalate with recovery
details instead. Only after verification, use the actual reply id and receipt:

```sh
telex handle --address session:a --id <message-id> --note "reply id=42 receipt=delivered"
```

See [Coordinate multiple sessions](../guides/multi-session.md) for the full
pattern, including the re-arm loop and attention phases.
