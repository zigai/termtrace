# Skill maintenance

These notes apply when maintaining the skill inside the `termtrace` source repository.

After the MCP tools change, update the skill so every tool name, parameter, and
`until` kind it mentions matches `src/cli/mcp/tools.rs`.

After the CLI graph changes:

- Update every CLI example in [the CLI reference](cli.md) that invokes a changed path.
- Keep discovery shallow: root help and the direct leaf help for the workflow.
  Do not copy generated command listings into the skill.
- Verify affected root and direct leaf help against the built binary. Do not
  recursively traverse help or pipe it through shell text filters.
- Run the repository's focused skill/CLI check when it is lightweight. Run
  broader tests once at the repository level rather than as part of a skill
  refresh.

After an SDK surface changes, update the row's per-language `status` in
`fixtures/conformance/sdk/matrix.json` and run `cargo test --locked --test cli sdk_contract`.

The refresh is complete only when examples invoke the tested CLI graph and the
skill explains clean text and JSON output, presented-screen truth, Python SDK
selection, and mutation/retry authority.
