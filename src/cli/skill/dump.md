# `dump`

Print the entire IR as JSON on stdout. Always JSON; no `--format` flag.
Useful when piping into `jq` for custom queries beyond what the built-in
commands offer.

```sh
ravelact dump | jq '.workflows[] | select(any(.triggers[]; .event.kind == "push"))'
```

A trigger's `event` is an object (`{"kind": "push"}`), so compare `.event.kind`,
not `.event`.
