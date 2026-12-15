# Seiji documentation

Use this map to find the document for your task.

## Start here

| Document | Read it to |
|---|---|
| [README](../README.md) | Learn what Seiji is and start it quickly. |
| [concepts.md](concepts.md) | Understand users, leases, devices, budgets, capacity, the reaper and isolation. |
| [glossary.md](glossary.md) | Find the meaning of a term. |

## Install and operate

| Document | Read it to |
|---|---|
| [install.md](install.md) | Install Seiji on an EC2 Mac or another Mac: accounts, sudoers, launchd, TLS, agents. |
| [configuration.md](configuration.md) | Look up every key of `seiji.json` and the contents of the data directory. |
| [cli.md](cli.md) | Use the `seiji` command: users, usage, tenant accounts, `doctor`, and the client commands `login`, `logout`, `token print` and `forward`. |
| [security.md](security.md) | Understand the trust boundaries, the root helpers, the file permissions and the known limits. |
| [troubleshooting.md](troubleshooting.md) | Find the cause and the fix of a problem. |

## Use

| Document | Read it to |
|---|---|
| [mcp.md](mcp.md) | Call the MCP tools and the HTTP API, set up an agent, and write flows. |
| [apps.md](apps.md) | Test your app on a Seiji device: install a build, or run Metro or another dev server through `seiji forward`. |
| [tern.md](tern.md) | Watch and drive your simulators in Tern: install the plugin, sign in, use the panel and the viewer. |

## Reference and development

| Document | Read it to |
|---|---|
| [architecture.md](architecture.md) | See the components, the privilege chain, the sequence diagrams, the data model and the design decisions. |
| [testing.md](testing.md) | Run the tests and check a real host. |
| [design/cluster.md](design/cluster.md) | Read the proposal, not built yet, to run Seiji on many hosts: replicated state, a control node, joining a host with one command, node capabilities, cluster jobs with no leader, and the node networks (Cloudflare Mesh, Tailscale, LAN). Its steps are in [design/cluster-plan.md](design/cluster-plan.md). |
| [viewer-performance.md](viewer-performance.md) | See where the viewer's time goes, what made it slow or broken, what is still open, and how to measure it. |

## Diagrams

| Diagram | Document |
|---|---|
| System context | [architecture.md](architecture.md) |
| Deployment on one Mac | [architecture.md](architecture.md) |
| `acquire_device` sequence | [architecture.md](architecture.md) |
| `run_flow` sequence | [architecture.md](architecture.md) |
| Viewer sequence | [architecture.md](architecture.md) |
| Lease lifecycle | [concepts.md](concepts.md) |
| Trust boundaries | [security.md](security.md) |
