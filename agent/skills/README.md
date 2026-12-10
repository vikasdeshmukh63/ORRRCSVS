# Orca Agent Skills

Always-available Agent Skills for Orca. The [awesome-agent-skills](https://github.com/heilcheng/awesome-agent-skills) index lists hundreds of community skills; this tree ships a searchable catalog plus offline copies of high-value official packs so the agent can load a full `SKILL.md` on demand instead of dumping every skill into every turn.

## Layout

| Path | Role |
|---|---|
| `catalog.json` / `catalog.compact.json` | Full awesome-agent-skills index (id, description, GitHub URL) |
| `bundled_index.json` | Offline Anthropic + Vercel skill summaries embedded in `agent-core` |
| `bundled/<id>/SKILL.md` | Full skill bodies + helpers used by `read_skill` |
| `scripts/sync-skills.sh` | Refresh catalog + bundled packs from upstream |

## How to use them

### Slash commands (chat composer)

| Command | Effect |
|---|---|
| `/skills` | Show bundled + catalog directory in chat |
| `/skill <id> [task]` | Arm a skill (and run `task` if provided) |
| `/frontend-design …` | Shortcut for a bundled skill id |

Type `/` and a few letters to search commands **and** skills in the slash popup. Catalog skills from [awesome-agent-skills](https://github.com/heilcheng/awesome-agent-skills) are always available (no install).

### Tools (automatic)

1. Every turn gets a compact **Bundled** index plus catalog pointer in the system prompt.
2. `list_skills` searches bundled skills and the awesome catalog.
3. `read_skill` loads the full `SKILL.md` from `bundled/`, workspace/user folders, or the catalog GitHub URL.
4. Slash-activated skills inject the full `SKILL.md` into that turn’s system prompt.

Set `ORCA_SKILLS_DIR` to add another root of `<name>/SKILL.md` folders.

## Refresh

```bash
agent/skills/scripts/sync-skills.sh
```

Requires network access. Re-run after pulling updates from heilcheng/awesome-agent-skills, anthropics/skills, or vercel-labs/agent-skills.

## Attribution

See `ATTRIBUTION.md` and `THIRD_PARTY_NOTICES.md`. Upstream licenses stay with each skill folder.
