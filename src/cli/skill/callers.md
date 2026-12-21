# `callers <target>...`

List every call site that references the given workflow or local-action target,
relative to the repository root. Reads from stdin (one path per line) when no
positional targets are given and stdin is piped (rg/grep convention).

```sh
ravelact callers .github/workflows/_build.yaml
ravelact callers .github/actions/setup
echo .github/workflows/_build.yaml | ravelact callers
```

`text` output is a status header followed by a `kind` / `location` / `detail`
table of call sites; with several targets, each target gets its own section
headed by its path (`no callers` when it has none). When no target has any
caller, only a one-line `no callers found` header is printed. `json` emits an array
of `{target, hits}` objects, preserving input order (empty `hits` are kept).
`markdown` emits a `### Callers` heading plus a table of targets and call
sites.

```text
callers  1 caller for .github/workflows/_build.yaml

CALLERS
kind      location                   detail
job-call  .github/workflows/ci.yaml  build::_jobcall
```

`kind` is `job-call`, `step`, `composite-step`, `annotated` or
`annotated-composite`. `detail` is `<job>::_jobcall` for a job call,
`<job>:<step index>` for a step, `_composite:<step index>` for a
composite-action step (both get `name=...` when the step is named), and
`<anchor> via dispatches|triggers` for an annotation.
