# Skills attribution

Orca ships skill metadata and selected full skills for default agent quality. Upstream projects own their licenses; keep LICENSE files inside each `bundled/` skill.

| Source | What we use | License / notes |
|---|---|---|
| [heilcheng/awesome-agent-skills](https://github.com/heilcheng/awesome-agent-skills) | Catalog index (`catalog.json`) of community skill links | Awesome-list metadata only; each linked skill keeps its own license |
| [anthropics/skills](https://github.com/anthropics/skills) | Official document, design, MCP, and related skills under `bundled/` | See each skill `LICENSE.txt` and `THIRD_PARTY_NOTICES.md` |
| [vercel-labs/agent-skills](https://github.com/vercel-labs/agent-skills) | React / web / deploy / writing skills under `bundled/` | See each skill license (typically MIT) |

Do not commit API keys or private skill packs here. User-local skills belong in `~/.orca/skills/` or the workspace `.orca/skills/` folder.
