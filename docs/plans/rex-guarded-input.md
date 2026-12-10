# Guarded pane input for rex

Request text for Superlogical; not sent (bd-plane-guarded-send-4tgwf).

## Context

flywheel types wake lines into agent panes through rex's `block input`. Checked
against rex 1.0.2-snapshot.3117, API revision 40: the call promises only that no
other input lands between the paste and its Enter. It has no status guard, no
quiet window, no turn, and no per-block last-key time.

A half-typed operator line is still in the box at paste time, and Enter sends
both lines. flywheel therefore reads the screen before every write (OSC 7501
record + a harness-specific input-box parser). The read and the write are two
calls, so a key can still land between them.

## Requested API

`block.input` (or a sibling) should accept:

- `if: "idle" | "prompt" | ...` — refuse instead of writing when the block's
  program status does not match.
- `quiet_ms: N` — refuse unless no key has been pressed in the block for N ms.
- `wait: true` — wait for the guard instead of refusing immediately.

and return:

- `turn: u64` — a monotonic count of completed input turns for the block.
- `started: bool` — whether this input started the program.

Plus one read:

- `block.last_key_ms` (or a key event on the existing subscription) so a client
  can compute the quiet window without polling the screen.

## Why

With `if`, `quiet_ms`, `turn` and `last_key_ms` a client can make typing safe
without any screen parsing: no write while a person is mid-line, no second
write for the same wake, and a verifiable landing. Today every caller
re-implements the same screen guess and still races.

## Acceptance

- A key pressed while a guarded input waits makes it refuse (or wait) rather
  than prepend to the operator's line.
- Two guarded inputs for the same block are serialized by `turn`; a repeated
  key can be detected as already applied.
- A blocked program refuses the input before any bytes are written.
- `last_key_ms` advances on every key, including keys a client did not send.
