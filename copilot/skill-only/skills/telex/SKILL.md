---
name: telex
description: Coordinate Telex messages between sessions, set up a Telex address or bridge, and record delivery and disposition. Use when given a Telex address or asked to set up Telex, receive work, or contact another session.
---

# Telex without lifecycle hooks

Run `telex copilot skill` for version-matched instructions and use
`telex copilot <subcommand> --help` for exact flags. For other harnesses
use `telex skill`.

This plugin runs no command hooks. Use only with a matching binary, daemon
and session bridge supporting authenticated host anchoring and idle retry
(not v0.3.2 or v0.4.0-rc.2). For older binaries or automatic pull waiter
guarding, use `telex@telex` instead. Never load both plugins.

Check each binding after resume, re-arm every pull waiter manually and
detach explicitly to withdraw attendance. On Windows keep `watch-bridge`
running after verifying push. Do not resume a deliberately stopped binding.
