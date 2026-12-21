# `browse`

Spawn a local HTTP server that bundles a React SPA over the IR and opens it
in the default browser. The page renders the workflow estate as an
interactive graph: nodes are workflows / local-actions / external-actions /
docker images, edges follow `uses` / `workflow_call`, and a side panel
shows per-node details (file, triggers, impact, trace) without leaving the
keyboard. Useful for ad-hoc exploration where a CLI table would be too
dense — e.g., visualizing which external actions a `push` event reaches.

- `--port <port>` — bind to a specific port (default: auto-assigned).
- `--no-open` — do not launch the browser; print the URL only.
- `--include-test-fixtures` — include local-action manifests under
  `tests/fixtures/**` (default: excluded to keep the dogfood view focused
  on production workflows).
- `--findings <PATH>` — overlay external SARIF findings in the UI (see
  `ravelact skill get findings`).
- The API is ConnectRPC: `POST /ravelact.browse.v1.BrowseService/<RpcName>`
  with a JSON or protobuf body (there are no `/api/*` routes).
  `BrowseService/GetRepo` returns 200 with `{host, owner, repo, ref}` when
  `origin` parses as `owner/repo` over `ssh://`, `git@host:` (SCP form),
  `https://`, or `http://`; userinfo and ports are tolerated, and the host is
  not checked against GitHub. Otherwise it returns 404 (`not_found`), e.g.
  when the directory is not a git repo, has no `origin` remote, `origin` is a
  local path or uses an unsupported scheme (`git://`, `file://`), or its path
  is not exactly `owner/repo`. The frontend hides the "Open in GitHub" link
  for local nodes when 404.

```sh
ravelact browse                          # opens http://127.0.0.1:<auto>/
ravelact browse --no-open --port 7878    # CI / agent friendly
```
