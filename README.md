# OpenMausBot

A POM plugin (`plugin_code: openmausbot`) that runs
[OpenMausBot](https://github.com/milind-soni/OpenMausBot), the open-source chat
app for a team of AI bots, inside POM: a verified Node.js runtime and the
pinned `openmausbot` npm package, its own chat interface edge to edge in POM,
and an engine named **POM** that points the bots at the node's models. User
guide: `docs/getting-started.md`; agent notes: `AGENTS.md`.

## Layout

| Path | What it is |
|---|---|
| `src/abi.rs` | C ABI v1 boundary (`create`, `ingest`, `query`, `free_buffer`, `shutdown`) |
| `src/lib.rs` | entry `pom_openmausbot_plugin_v1` and the operation dispatch |
| `src/context.rs` | `host.configure`: gateway, dedicated MCP credential, workspace root, host API, preferences |
| `src/installer.rs` | pinned Node.js download, `npm ci` from `runtime/`, POM engine and MCP servers in OpenMausBot's config |
| `src/supervisor.rs` | background install, the server process group, status for the screen, admin MCP server settings and the POM MCP links |
| `src/tools.rs` | `rpc.tools.call`: the MCP tools of `release/manifest.json` over OpenMausBot's headless CLI |
| `src/pom_mcp.rs` | rmcp client session on the node's `/mcp?plugins=harness` (event relay only; the bots' connector is the plain `/mcp`), harness events into rooms, `room.message` to the node |
| `src/bridge.rs` | authenticated loopback bridge that mounts the web app under the POM proxy |
| `runtime/` | `package.json` and lockfile of the pinned `openmausbot` package |
| `ui/manifest.json` | `pom-plugin-ui/v1`: menu, routes, screens, i18n, docs, assets |
| `ui/src/host/` | the only code that reads `__POM_HOST__` (SDK helpers, `ready()`) |
| `ui/src/screens/` | one export per screen named in the manifest |
| `i18n/` | catalogs with bare keys; the build prefixes `openmausbot.` |
| `release/manifest.json` | release contract: ABI, `feature_set`, sandbox, MCP `tools` |
| `scripts/` | UI build, native build, packaging, CI plan, license server upload |
| `tests/contract.rs` | static contract checks of both manifests |

## MCP servers

POM supplies OpenMausBot with a dedicated node-local `/mcp` key through
`host.configure`; it is distinct from the inference key and is never entered
or returned by the plugin UI. OpenMausBot registers the POM server automatically.
The **MCP servers** button (a server icon on the window title bar, beside the phone icon of Phone access) lets the node's admin add or
remove additional streamable-HTTP MCP endpoints, with an optional Bearer token.
Other OpenMausBot settings and MCP entries are preserved; credentials are
redacted from the management RPC and stored in the private config file.

## Build and verify

```bash
scripts/build-ui.sh
POM_UI_REQUIRE_DIST=1 cargo test --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
tests/test_ci_plan.sh
scripts/package.sh --platform linux-x86_64 --version 0.1.0
```

`scripts/package.sh` writes `dist-release/pom-plugin-openmausbot-<platform>.<ext>`, its
metadata and `pom-plugin-<platform>.json`, the manifest a GitHub release
attaches so the POM can install it from **Plugins > Add from GitHub**.

## Release

Run the **Publish plugin release** workflow with the platforms and a
`vX.Y.Z` tag per platform. A prerelease stays on GitHub; a stable release is
also uploaded to the license server (`POM_RELEASE_TOKEN`, `POM_RELEASE_API`
secrets), the POM's fallback when GitHub refuses or rate-limits.

## Local development in a POM node

With `POM_DEV_MODE=1` and this repository mounted next to the POM (under
`/opt/pom/dev-plugins`), **Plugins** offers a rebuild that runs the
`development.rebuild` steps of `ui/manifest.json`, then `cargo build`, and
installs the result without a license.
