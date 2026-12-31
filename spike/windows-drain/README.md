# Windows diagnostics-drain exit spike

**Engineering choice:** retain an in-process best-effort diagnostics writer for
the tested NTFS operations, with a bounded application-level drain and permission
to lose unfinished diagnostics at process exit. This experiment supports that
choice for this fixture; it does not establish a universal Windows exit bound.
Product changes belong to [#268](https://github.com/lossyrob/telex/pull/268),
related to [#265](https://github.com/lossyrob/telex/issues/265).

## Run

Requires Windows, a local NTFS temporary directory, and the Rust MSVC toolchain.
The reproducer uses only `std` plus direct Win32 FFI. It is intentionally outside
Cargo targets and default CI; no Telex installation, daemon, database, credentials,
or administrator privileges are needed.

From this directory in PowerShell:

```powershell
$build = Join-Path $env:TEMP ("telex-drain-build-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $build -ErrorAction Stop | Out-Null
try {
    $binary = Join-Path $build "windows_exit_spike.exe"
    rustc --edition=2021 -D warnings -O .\windows_exit_spike.rs -o $binary
    if ($LASTEXITCODE -ne 0) { throw "Spike compilation failed" }
    & $binary
    if ($LASTEXITCODE -ne 0) { throw "Spike trials failed" }
    & $binary --self-test
    if ($LASTEXITCODE -ne 0) { throw "Spike failure-path checks failed" }
} finally {
    Get-ChildItem -LiteralPath $build -File | Remove-Item
    Remove-Item -LiteralPath $build
}
```

A successful run ends with `passed held=24 controls=12`; `--self-test` ends with
`self-test passed=3`. Unsupported oplocks, mismatches, timeouts, and cleanup
failures are errors, not skipped or successful trials. Output omits user paths
and process identities.

## Measurement and safety

The parent creates fresh `history` and `stage` files, requests a real exclusive
NTFS level-1 oplock, then starts its own child writer. It waits for the kernel
oplock-break event and verifies that the child remains alive with I/O unfinished
for 200 ms. `open-write` appends to `history`; `replace` renames `stage` over
`history`, with the oplock held on `stage`.

The child main thread receives an exit command on stdin and calls
`std::process::exit(42)` while its worker is blocked. The parent measures from
the command write through the exact child process handle becoming signaled,
then checks exit code 42 and unfinished I/O **before** releasing the oplock.
Baseline controls have no oplock; release controls release it and verify the
resulting file bytes before sending the exit command. Each operation has twelve
held-at-exit trials and three of each control.

Wait ceilings are 10 seconds for a kernel break or measured exit, 5 seconds for
control I/O completion, and 3 seconds each for cancellation and child teardown.
Pending `OVERLAPPED` storage, its event, and its file handle remain alive through
`CancelIoEx` and observed completion. Every normal error/unwind releases the
oplock before terminating and reaping the child. A private kill-on-close Job
Object contains only that fixture child; it starts I/O only after assignment.
Cleanup removes only fixed fixture filenames and their newly created directories.
There is no recursive deletion or process-name-based termination.

Failure-path checks cover a missing break while an oplock request is pending,
failure after a live blocked writer is observed, and an exit-command timeout.
Each requires its specific error, child reap, and fixture removal. If cleanup
cannot establish completion within its ceiling, the harness aborts without
unwinding through potentially kernel-referenced storage; process teardown closes
the fixture job. Abrupt termination can leave disposable fixture directories.

## Results

The original experiment ran on Windows 10.0.26300, NTFS, Rust 1.99.1,
`x86_64-pc-windows-msvc`. All 24 held-at-exit trials signaled before the parent
released I/O; all 12 controls completed their I/O. The largest observed exit
measurement was 1,496 us (1.496 ms).

| Operation | Mode | Trials | Min / median / max (us) |
| --- | --- | --- | --- |
| open-write | baseline | 3 | 1176 / 1205 / 1291 |
| open-write | release-control | 3 | 1244 / 1267 / 1332 |
| open-write | held-at-exit | 12 | 1286 / 1385 / 1475 |
| replace | baseline | 3 | 1033 / 1247 / 1388 |
| replace | release-control | 3 | 1183 / 1196 / 1320 |
| replace | held-at-exit | 12 | 1212 / 1356 / 1496 |

Original source SHA256:
`d12af87b245a49a9fc1ae1b19be68ef43d0f99c17395bf1cf533a9fe39d315ba`.
Original raw-output SHA256:
`11629207a6e029864a4c310136b7a11d9476461daf3dbf003fcbccc651f8a9e3`.
The supplied files were hash-verified. Raw output and binaries are not committed.
The published source hardens failure cleanup and removes path/PID output.

The hardened source was rerun on the same host on 2026-11-28: 24/24 held trials,
12/12 controls, and 3/3 failure-path checks passed, with no fixture directories
left behind. This recorded run measured:

| Operation | Mode | Trials | Min / median / max (us) |
| --- | --- | --- | --- |
| open-write | baseline | 3 | 1160 / 1207 / 1215 |
| open-write | release-control | 3 | 1313 / 1339 / 1382 |
| open-write | held-at-exit | 12 | 1280 / 1344 / 1402 |
| replace | baseline | 3 | 1180 / 1282 / 1344 |
| replace | release-control | 3 | 1232 / 1260 / 1359 |
| replace | held-at-exit | 12 | 1255 / 1298 / 1460 |

Measured hardened-source SHA256:
`718f477bf59b126cf2ddda988b8ac6144f6fd3844a529679834b644948d46e64`.
Timings are samples from one run, not thresholds that subsequent runs must meet.

An exact-committed-source attempt at
`8d2837a7a2a87dcb4cf33de0af1c82f4cf6a8e9c` stopped after six controls and two
held-at-exit trials: the next `open-write` setup returned
`ERROR_OPLOCK_NOT_GRANTED` (300). Its three failure-path checks had passed.
No fixture process or directory remained after the refusal. This was a setup
failure, not a measured exit timeout, and is not included in the complete-run
table. The harness does not automatically retry denied grants. The specific
cause was not captured; [Windows may refuse a level-1 oplock when another handle
is open, or for other reasons](https://learn.microsoft.com/en-us/windows/win32/fileio/types-of-opportunistic-locks#level-1-opportunistic-locks).
No antivirus, driver, or other process is identified as the cause.

## Limits

This is evidence for a diagnostics-drain engineering choice, not a latency SLA
or a proof for arbitrary drivers, filter drivers, antivirus, remote filesystems,
DLL teardown, or filesystem calls generally. Native filesystem setup and cleanup
calls are synchronous; their behavior under a wedged driver is not bounded by these wait
ceilings. A kill-on-close job also cannot promise instantaneous kernel teardown
under such a driver. Small local samples do not establish tail latency.

The fixture exercises neither Telex's runtime and application drain deadline nor
Postgres/Entra or the bridge. It does not explain the two original daemon exits,
prove preservation of diagnostics at exit, or compare an out-of-process writer.
No issue closure, product implementation, CI watcher, merge, or release is part
of this spike.
