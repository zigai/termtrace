# Repeatable testing

Prefer `termtrace test` scenarios to sleeps or human timing. Every attempt,
including a rerun, must launch a fresh canonical session.

Run the bundled example (`examples/ready.termtrace.json` under this skill directory, or `$SKILLS_REPOSITORY/catalog/global/termtrace/examples/ready.termtrace.json` when installed from the skills catalog) without copying it into the project:

```sh
termtrace test <skill-dir>/examples/ready.termtrace.json --artifacts "$HOME/.cache/termtrace-scenario-artifacts"
```

Treat the example as a shape to adapt, not a reason to add generated scaffolding to the application repository.

## Isolation

- Prefer `--clear-env --copy-env PATH --color-policy never` or a typed client
  environment object.
- Pass secret environment specifications through standard input or driver APIs,
  never command-line values.
- Use `--output-byte-budget` to terminate runaway output without truncating
  canonical evidence.
- When developing inside the `termtrace` repository itself, reuse its framework-neutral fixtures under `fixtures/programs/terminal/` for line input, alternate-screen behavior, and terminal-query responses.

## Completion criterion

A test run is complete only when every attempt has a distinct canonical path. For
each failure, report the failed step, canonical path, final observation, and
atomic failure directory.
