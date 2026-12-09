# OpenMausBot

Open **OpenMausBot** in the POM sidebar. The first visit installs it by itself, behind POM's installer: a progress bar with the current step (downloading the Node.js runtime, installing OpenMausBot, connecting to POM's models). When it finishes, the OpenMausBot chat app opens edge to edge. If something fails, the error is shown with **Try again**, which retries without losing bots or chats. Later visits open the app directly.

## What is installed

- Node.js 24 (an official nodejs.org build, checked against its SHA-256) and the official `openmausbot` npm package at a pinned version, installed with `npm ci` from a lockfile shipped inside the plugin, so npm verifies every package. Nothing has to exist on the machine beforehand.
- Program files live next to POM's plugin database, in `openmausbot/` (`install.log` and `server.log` are there too). Bots, chats and settings live in the POM workspace under `.openmausbot/`.

## Models

The plugin adds an engine named **POM** to OpenMausBot (an OpenAI-compatible instance in its `config.json`) that points at this node's own `/v1`, and lists every model the node serves. Each time OpenMausBot starts it checks the default: a model the node no longer serves gives way to the first deployed one. Use **Refresh models** in OpenMausBot after deploying a new model. Choose it in a bot's model picker or during OpenMausBot's onboarding ("Other ways to connect"). The node's gateway key is handed to the server in its environment and is never written to disk. Other engines (Claude, ChatGPT/Codex, OpenCode and the rest) stay available in OpenMausBot's own settings.

## Working with the harness (MCP)

OpenMausBot and the POM harness plugin reach each other through the node's MCP server (`/mcp`).

- **Agents to bots.** OpenMausBot offers six tools to any MCP client of the node, named `openmausbot.<tool>`: `list_bots`, `list_rooms`, `send {bot, text, room?}` (returns at once; with a room the message names the bot there), `run {bot, task}` (starts a job and returns a `run_id`; when the job ends, the conversation that started it receives the event `run.finished`, `run.needs_input` or `run.failed` with `run_id`, `bot`, `status` and the bot's reply in `output`), `wait_run {run_id}` (checks a job: `status` is `done`, `needs_input` or `failed` with the reply, or `running`; there is no need to call it again, the event announces the end) and `read_room {room, since?}` (messages and a `cursor` to read only newer ones next time). Every tool answers within a few seconds. Bot, room and thread names that start with `-` or contain control characters are refused. OpenMausBot must be installed; a call starts the plugin when it is closed.
- **Bots to agents.** POM supplies OpenMausBot a dedicated key with `plugin_tools` permission through `host.configure`; it is distinct from the model key and is not entered in the screen or returned by RPC. OpenMausBot registers an MCP server named **pom** in its config (`mcpServers.pom`, the node's plain `/mcp` with that key as a Bearer token), so every bot sees the node's built-in tools and reaches any POM plugin on demand: `pom.plugins` lists them, `pom.open_plugin {code}` and `pom.close_plugin {code}` add or drop a plugin's tools, and `pom.plugin_tools {code}` plus `pom.call {tool, arguments}` serve clients that do not refresh the tool list. For example, ask a bot to use `pom.plugins`, then `pom.call`, to start a harness agent (`harness.start_agent`, `harness.send_message`, `harness.read_agent`, `harness.stop_agent`). The runtime writes the credential to OpenMausBot's private `config.json` MCP entry and refreshes it when POM reconfigures the plugin.
- **Agent news in the room.** With the key saved, the plugin listens to the agent events of the harness and DeepSeek Harness plugins (whichever is installed when OpenMausBot starts) and posts, marked `[harness]` or `[deepseek]`, `finished`, `needs input` and `failed` into the room that started the agent. The bots' calls go to the node directly, so tell the bots in the team brief to name each agent they start `#<room> <label>` (for example `#launch fix the tests`): the first event of an agent records its room in `openmausbot/agent-rooms.json`, and an agent without that name is not posted anywhere. A bot message in a room that contains `@harness` is sent to the agents connected over MCP as a `room.message` event.

These links live while OpenMausBot runs: it opens on demand, so events of an agent that ends while the plugin is closed are not posted.

## Add your own MCP servers

Use OpenMausBot's own MCP settings inside the app. The built-in **pom** connection is managed by POM: leave it as it is.

## Access and safety

OpenMausBot is local to this node. The plugin presents everyone who opens its screen in POM as OpenMausBot's owner, so an authenticated POM operator who can open this plugin can manage all of it, including bots that run commands on this machine and any stored provider keys. Do not grant POM UI access to untrusted operators. OpenMausBot's own port listens on loopback only, and browsers that reach it directly (outside POM) still have to pair.

Closing the plugin from the menu stops the server and everything it started (bot engines, shells, browsers).

## Phone access

By default OpenMausBot is reachable only through POM. To use the OpenMausBot phone app, open **Phone access** (bottom right of the screen) and choose:

- **MausBot tunnel**: a free public HTTPS address from OpenMausBot. Sign in to an OpenMausBot account right there (an 8-digit code arrives by email). Traffic passes through OpenMausBot's servers.
- **Tailscale**: only devices on your tailnet. Tailscale must be installed and signed in where the node runs (inside the container, in Docker) and on the phone. On Linux, allow the node's user once with `sudo tailscale set --operator=$USER`.

If the access you chose fails to start, OpenMausBot still opens, on this machine only, and Phone access shows why. Fix the cause and save again (or restart) to try it once more.
- **Local network** (can be combined with either): not encrypted. In Docker with bridge networking the QR carries the container address, which phones cannot reach.

Saving restarts OpenMausBot on a fixed port (8799 by default). Then pair the phone in OpenMausBot's **Settings, Phone & devices** and scan the QR inside the OpenMausBot app. Anyone who pairs reaches bots that run commands on this machine: pair only your own devices.

