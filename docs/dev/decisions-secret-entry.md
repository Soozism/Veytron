# Decisions: secret entry and sensitive CLI input

## Breaking CLI change (announced)

Sensitive text no longer travels on the command line, where shell
history and process listings would carry it. These invocations
**break** and must migrate:

| Before | After |
| --- | --- |
| `veytron agent run "<task>"` | `veytron agent run --task-file task.txt` or `printf %s "<task>" \| veytron agent run --task-stdin` |
| `veytron workflow draft "<instruction>"` | `--instruction-file <path>` / `--instruction-stdin` |
| `veytron workflow run <id> --input '<json>'` | `--input-file <path>` / `--input-stdin` (absent both still means `{}`) |
| `veytron capability run <id> --input '<json>'` | `--input-file <path>` / `--input-stdin` |
| `veytron mcp run <id> --input '<json>'` | `--input-file <path>` / `--input-stdin` |

There is no compatibility shim: accepting the old argv form "just
in case" would keep the leak the change exists to close.

## Rules

- API keys are entered only at a hidden terminal prompt
  (`--key-from-terminal`): echo is disabled **before** the prompt
  is printed, so type-ahead keystrokes are never echoed, and echo
  is restored on every exit path. Non-terminal secret entry is
  refused, never echoed as a fallback.
- `--*-stdin` sources are for pipes and redirects only. On a
  terminal they would echo the sensitive input to the screen and
  scrollback, so they are refused with the safe alternatives
  named (pipe it, or use the matching `--*-file`).
- Secret buffers owned by the CLI are overwritten before drop
  (std-only fill plus compiler fence, no zeroize dependency):
  the terminal line buffer, and the raw JSON text after parsing.
  The API key is copied exactly once, into the runtime
  `SecretValue`, which likewise overwrites on drop. Copies a
  caller makes into plain `String`s are outside this guarantee.
- Secrets still persist only in the OS keychain
  (`05-data/config-and-secrets.md`); nothing here writes them to
  the store, journal, or audit log.
